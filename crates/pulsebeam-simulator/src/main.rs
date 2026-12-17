//! The test harness owns shared simulation resources outside service turns.
#![allow(clippy::disallowed_types)]
#![cfg_attr(
    test,
    allow(
        clippy::unreachable,
        clippy::string_slice,
        clippy::disallowed_methods,
        clippy::float_cmp,
        clippy::arithmetic_side_effects,
    )
)]

// Determinism shims. These override libc symbols for the whole process, so they must be linked
// into the test binary rather than living in a helper crate.
#[cfg(test)]
mod seed;
#[cfg(test)]
mod sim_clock;
#[cfg(test)]
mod sim_rand;
#[cfg(test)]
mod tests;

#[cfg(test)]
fn sim_unix_nanos() -> i64 {
    i64::try_from(sim_clock::unix_time().as_nanos())
        .expect("simulated UTC fits in the media clock era")
}

fn main() {}
