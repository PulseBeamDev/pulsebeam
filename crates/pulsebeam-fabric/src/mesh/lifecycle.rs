use vstd::prelude::*;

verus! {

pub const HOLD_SECONDS: u64 = 1;

pub enum HoldAction {
    ClearPending,
    Switch,
    PreserveHold,
    RestartHold,
}

pub open spec fn mature(age: Option<u64>) -> bool {
    age.is_some() && age.unwrap() >= HOLD_SECONDS
}

pub fn route_action(same_path: bool, active_valid: bool, preferred_age_s: Option<u64>) -> (action: HoldAction)
    ensures
        action is ClearPending <==> same_path,
        action is Switch <==> !same_path && (!active_valid || mature(preferred_age_s)),
        action is PreserveHold <==> !same_path && active_valid && preferred_age_s == Some(0),
        action is RestartHold <==> !same_path && active_valid && preferred_age_s.is_none(),
{
    if same_path {
        HoldAction::ClearPending
    } else if !active_valid {
        HoldAction::Switch
    } else {
        match preferred_age_s {
            Some(age) if age >= HOLD_SECONDS => HoldAction::Switch,
            Some(_) => HoldAction::PreserveHold,
            None => HoldAction::RestartHold,
        }
    }
}

pub open spec fn relay_excluded(incumbent_relays: Seq<u128>, node: u128) -> bool {
    forall |i: int| 0 <= i < incumbent_relays.len() ==> #[trigger] incumbent_relays[i] != node
}

pub open spec fn admissible_edge(incumbent_relays: Seq<u128>, to: u128, starts_at_source: bool, ends_at_destination: bool) -> bool {
    relay_excluded(incumbent_relays, to)
        && !(incumbent_relays.len() == 0 && starts_at_source && ends_at_destination)
}

#[allow(clippy::indexing_slicing, reason = "Verus proves the relay index is in bounds")]
pub fn standby_admits(incumbent_relays: &[u128], to: u128, starts_at_source: bool, ends_at_destination: bool) -> (allowed: bool)
    ensures
        allowed == admissible_edge(incumbent_relays@, to, starts_at_source, ends_at_destination),
{
    if incumbent_relays.is_empty() && starts_at_source && ends_at_destination {
        return false;
    }
    let mut i = 0;
    while i < incumbent_relays.len()
        invariant
            i <= incumbent_relays@.len(),
            forall |j: int| 0 <= j < i ==> #[trigger] incumbent_relays@[j] != to,
        decreases incumbent_relays@.len() - i,
    {
        if incumbent_relays[i] == to {
            return false;
        }
        i = i.saturating_add(1);
    }
    true
}

pub open spec fn edge_on_standby(incumbent_relays: Seq<u128>, path: Seq<u128>, i: int, source: u128, destination: u128) -> bool {
    admissible_edge(incumbent_relays, path[i + 1], path[i] == source, path[i + 1] == destination)
}

pub proof fn standby_path(incumbent_relays: Seq<u128>, path: Seq<u128>, source: u128, destination: u128)
    requires
        path.len() >= 2,
        path.first() == source,
        path.last() == destination,
        forall |i: int| 0 <= i < path.len() - 1 ==>
            #[trigger] edge_on_standby(incumbent_relays, path, i, source, destination),
    ensures
        forall |i: int| 0 < i < path.len() ==> #[trigger] relay_excluded(incumbent_relays, path[i]),
        incumbent_relays.len() == 0 ==> path.len() > 2,
{
    assert forall |i: int| 0 < i < path.len() implies #[trigger] relay_excluded(incumbent_relays, path[i]) by {
        assert(edge_on_standby(incumbent_relays, path, i - 1, source, destination));
    }
    if path.len() == 2 {
        assert(edge_on_standby(incumbent_relays, path, 0, source, destination));
    }
}

} // verus!
