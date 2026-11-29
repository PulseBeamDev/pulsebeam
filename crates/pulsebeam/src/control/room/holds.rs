use vstd::prelude::*;

verus! {

pub(crate) enum Hold {
    None,
    Reserved,
    Live,
}

pub(crate) fn has_space(live: usize, reserved: usize, capacity: usize) -> (space: bool)
    ensures space == ((live as int + reserved as int) < capacity as int),
{
    match capacity.checked_sub(live) {
        Some(remaining) => reserved < remaining,
        None => false,
    }
}

/// Replace the contribution of one participant. A live participant with any
/// number of extra reservations still contributes only to the live count.
pub(crate) fn replace_hold(
    live: usize,
    reserved: usize,
    prior: Hold,
    next: Hold,
) -> (counts: Option<(usize, usize)>)
    ensures
        match counts {
            Some((l, r)) => {
                l as int == live as int - (if prior is Live { 1int } else { 0 })
                    + (if next is Live { 1int } else { 0 })
                && r as int == reserved as int - (if prior is Reserved { 1int } else { 0 })
                    + (if next is Reserved { 1int } else { 0 })
            },
            None => (prior is Live && live == 0) || (prior is Reserved && reserved == 0)
                || (next is Live && !(prior is Live) && live == usize::MAX)
                || (next is Reserved && !(prior is Reserved) && reserved == usize::MAX),
        },
{
    let live_prior = if let Hold::Live = prior { 1 } else { 0 };
    let res_prior = if let Hold::Reserved = prior { 1 } else { 0 };
    let live_next = if let Hold::Live = next { 1 } else { 0 };
    let res_next = if let Hold::Reserved = next { 1 } else { 0 };
    match (live.checked_sub(live_prior), reserved.checked_sub(res_prior)) {
        (Some(live_base), Some(res_base)) => {
            match (live_base.checked_add(live_next), res_base.checked_add(res_next)) {
                (Some(live_total), Some(res_total)) => Some((live_total, res_total)),
                _ => None,
            }
        }
        _ => None,
    }
}

}
