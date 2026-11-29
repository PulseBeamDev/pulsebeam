use vstd::prelude::*;

verus! {

pub const MAX_AGE_NS: i64 = 3_000_000_000;
// 500 ppm, both the rate allowance between observations and the slew limit.
pub const SLEW_DIVISOR: i64 = 2_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Discipline {
    Unqualified,
    Locked,
    Holdover,
    Slewing,
}

pub struct Anchor {
    pub wall_ns: i64,
    pub expires_ns: i64,
    pub correction_ns: i64,
    pub error_ns: Option<u64>,
    pub discipline: Discipline,
    pub evidence_generation: u64,
}

pub struct Projection {
    pub wall_ns: i64,
    pub uncertainty_ns: Option<u64>,
    pub discipline: Discipline,
    pub evidence_generation: u64,
}

pub open spec fn rate_allowance(age: int) -> int {
    age / SLEW_DIVISOR as int
}

pub open spec fn slew_budget(age: int) -> int {
    rate_allowance(if age < MAX_AGE_NS { age } else { MAX_AGE_NS as int })
}

pub open spec fn slew(anchor: Anchor, age: int) -> int {
    let limit = slew_budget(age);
    let correction = anchor.correction_ns as int;
    if correction < -limit { -limit } else if correction > limit { limit } else { correction }
}

pub open spec fn wall(anchor: Anchor, age: int) -> int {
    anchor.wall_ns as int + age + slew(anchor, age)
}

pub open spec fn expired(anchor: Anchor, age: int) -> bool {
    age >= MAX_AGE_NS || wall(anchor, age) >= anchor.expires_ns
}

pub open spec fn fits_i64(ns: int) -> bool {
    i64::MIN <= ns <= i64::MAX
}

pub open spec fn can_map(anchor: Anchor, age: int) -> bool {
    // The elapsed displacement must fit independently of the final wall coordinate.
    fits_i64(age + slew(anchor, age)) && fits_i64(wall(anchor, age))
}

pub open spec fn aged_error(anchor: Anchor, age: int) -> int {
    anchor.error_ns->Some_0 as int + rate_allowance(age)
}

pub open spec fn qualified(anchor: Anchor, age: int) -> bool {
    &&& age >= 0
    &&& can_map(anchor, age)
    &&& !expired(anchor, age)
    &&& anchor.discipline is Locked
    &&& anchor.error_ns is Some
    &&& aged_error(anchor, age) <= u64::MAX
}

pub open spec fn has_reference(result: Option<Projection>) -> bool {
    result is Some && result->Some_0.uncertainty_ns is Some
}

pub open spec fn generation(anchor: Anchor, age: int) -> int {
    if expired(anchor, age) && (anchor.discipline is Locked || anchor.discipline is Slewing)
        && anchor.evidence_generation < u64::MAX {
        anchor.evidence_generation as int + 1
    } else {
        anchor.evidence_generation as int
    }
}

pub proof fn monotonic(anchor: Anchor, earlier: i64, later: i64)
    requires 0 <= earlier <= later,
    ensures
        wall(anchor, earlier as int) <= wall(anchor, later as int),
        expired(anchor, earlier as int) ==> expired(anchor, later as int),
        qualified(anchor, later as int) ==> qualified(anchor, earlier as int),
        qualified(anchor, later as int) ==> aged_error(anchor, earlier as int) <= aged_error(anchor, later as int),
{
    assert(0 <= slew_budget(earlier as int) <= slew_budget(later as int));
    assert(slew_budget(later as int) - slew_budget(earlier as int) <= later as int - earlier as int);
    assert(slew(anchor, later as int) - slew(anchor, earlier as int) >= earlier as int - later as int);
    assert(0 <= earlier as int + slew(anchor, earlier as int));
}

pub open spec fn within(value: int, center: int, radius: int) -> bool {
    center - radius <= value <= center + radius
}

// Calibration bounds the unslewed target; the anchor's error reserves the entire
// correction. The elapsed-time premise supplies the rate allowance, not a clock oracle.
pub proof fn qualified_interval(anchor: Anchor, age: i64, calibrated: int, actual: int, error: nat)
    requires
        qualified(anchor, age as int),
        within(calibrated, anchor.wall_ns as int + anchor.correction_ns as int, error as int),
        within(actual, calibrated + age, rate_allowance(age as int)),
        error + if anchor.correction_ns >= 0 { anchor.correction_ns as int }
            else { -(anchor.correction_ns as int) } <= anchor.error_ns->Some_0 as int,
    ensures within(actual, wall(anchor, age as int), aged_error(anchor, age as int)),
{
    assert(0 <= slew_budget(age as int));
}

fn checked_wall(anchor: &Anchor, age: i64) -> (result: Option<i64>)
    requires age >= 0,
    ensures
        (result is Some) == can_map(*anchor, age as int),
        result is Some ==> result->Some_0 as int == wall(*anchor, age as int),
{
    let budget = (if age < MAX_AGE_NS { age } else { MAX_AGE_NS }) / SLEW_DIVISOR;
    let lower = 0i64.checked_sub(budget)?;
    let shift = if anchor.correction_ns < lower {
        lower
    } else if anchor.correction_ns > budget {
        budget
    } else {
        anchor.correction_ns
    };
    let delta = age.checked_add(shift)?;
    anchor.wall_ns.checked_add(delta)
}

pub fn project(anchor: Anchor, age: i64) -> (result: Option<Projection>)
    ensures
        (result is Some) == (age >= 0 && can_map(anchor, age as int)
            && (!(anchor.discipline is Locked) || expired(anchor, age as int) || qualified(anchor, age as int))),
        has_reference(result) == qualified(anchor, age as int),
        has_reference(result) ==> age < MAX_AGE_NS,
        result is Some ==> {
            let estimate = result->Some_0;
            &&& estimate.wall_ns as int == wall(anchor, age as int)
            &&& estimate.discipline == if expired(anchor, age as int) { Discipline::Holdover } else { anchor.discipline }
            &&& estimate.evidence_generation as int == generation(anchor, age as int)
            &&& estimate.uncertainty_ns is Some ==> estimate.uncertainty_ns->Some_0 as int == aged_error(anchor, age as int)
        },
{
    if age < 0 {
        return None;
    }
    let wall_ns = checked_wall(&anchor, age)?;
    let expired = age >= MAX_AGE_NS || wall_ns >= anchor.expires_ns;
    let discipline = if expired { Discipline::Holdover } else { anchor.discipline };
    let uncertainty_ns = match discipline {
        Discipline::Locked => {
            let error = anchor.error_ns?;
            let age_error = (age / SLEW_DIVISOR) as u64;
            Some(error.checked_add(age_error)?)
        },
        _ => None,
    };
    let evidence_generation = if expired {
        match anchor.discipline {
            Discipline::Locked | Discipline::Slewing => anchor.evidence_generation.saturating_add(1),
            _ => anchor.evidence_generation,
        }
    } else {
        anchor.evidence_generation
    };
    Some(Projection { wall_ns, uncertainty_ns, discipline, evidence_generation })
}

}
