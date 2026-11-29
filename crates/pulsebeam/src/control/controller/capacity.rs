use vstd::prelude::*;

verus! {

/// Counts physical connections, not participants, rooms, or unredeemed placements.
/// A successor needs its own unit until its predecessor is released.
pub(crate) fn allows_connection(
    limit: Option<usize>,
    installed: usize,
    pending: usize,
    retiring: usize,
) -> (allowed: bool)
    ensures
        allowed == match limit {
            None => true,
            Some(max) => (installed as int + pending as int + retiring as int) < max as int,
        },
{
    match limit {
        None => true,
        Some(max) => match installed.checked_add(pending) {
            Some(sum) => match sum.checked_add(retiring) {
                Some(used) => used < max,
                None => false,
            },
            None => false,
        },
    }
}

}
