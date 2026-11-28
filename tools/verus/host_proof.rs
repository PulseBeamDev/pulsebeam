use vstd::prelude::*;

verus! {
pub fn bounded_add(used: u64, charge: u64, limit: u64) -> (result: Option<u64>)
    ensures
        match result {
            Some(total) => total as int == used as int + charge as int && total <= limit,
            None => used as int + charge as int > limit as int,
        },
{
    match used.checked_add(charge) {
        Some(total) if total <= limit => Some(total),
        _ => None,
    }
}
}
