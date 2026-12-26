use vstd::prelude::*;

verus! {

pub fn issued(serial: u64, greatest: u64) -> (valid: bool)
    ensures valid == (0 < serial <= greatest),
{
    serial != 0 && serial <= greatest
}

pub enum Action {
    Invalid,
    Withdraw,
    Reselect,
    Replace,
}

/// Only called for a live declaration. Replacement still requires fresh
/// receiver-owned SSRCs accepted by the association.
pub fn classify(
    current: Option<(u64, u32, u32)>,
    serial: u64,
    selection: u32,
    primary: u32,
    repair: u32,
) -> (action: Action)
    ensures
        action is Invalid <==> selection == 0 && (primary != 0 || repair != 0),
        action is Withdraw <==> selection == 0 && primary == 0 && repair == 0,
        action is Reselect <==> selection != 0 && current == Some((serial, primary, repair)),
        action is Replace <==> selection != 0 && current != Some((serial, primary, repair)),
{
    if selection == 0 {
        return if primary == 0 && repair == 0 { Action::Withdraw } else { Action::Invalid };
    }
    match current {
        Some((previous, ssrc, rtx)) if previous == serial && ssrc == primary && rtx == repair => Action::Reselect,
        _ => Action::Replace,
    }
}

} // verus!
