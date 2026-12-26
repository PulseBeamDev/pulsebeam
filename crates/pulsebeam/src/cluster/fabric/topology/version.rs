use vstd::prelude::*;

verus! {

pub fn advance(serial: u64) -> (next: Option<u64>)
    ensures
        next.is_some() == (serial < u64::MAX),
        next.is_some() ==> next.unwrap() as int == serial as int + 1,
{
    serial.checked_add(1)
}

pub enum Update {
    Ignore,
    Conflict,
    Install,
}

pub fn classify(old: (u64, u64), new: (u64, u64), local: bool, identical: bool) -> (action: Update)
    ensures
        action is Ignore <==> new.0 < old.0 || (new.0 == old.0 && (new.1 < old.1 || (new.1 == old.1 && identical))),
        action is Conflict <==> (new == old && !identical) || (local && (new.0 > old.0 || (new.0 == old.0 && new.1 > old.1))),
        action is Install <==> !local && (new.0 > old.0 || (new.0 == old.0 && new.1 > old.1)),
{
    if new.0 < old.0 || (new.0 == old.0 && new.1 < old.1) {
        return Update::Ignore;
    }
    if new.0 == old.0 && new.1 == old.1 {
        return if identical { Update::Ignore } else { Update::Conflict };
    }
    if local { Update::Conflict } else { Update::Install }
}

} // verus!
