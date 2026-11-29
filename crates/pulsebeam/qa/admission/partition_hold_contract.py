"""Prove the production partition counters replace exactly one participant contribution."""

from checked_proof import Claim, run_claim


DELTA = "r as int == reserved as int - (if prior is Reserved { 1int } else { 0 })"

if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam:partition_hold_capacity",
        source_path="crates/pulsebeam/src/control/room/holds.rs",
        function="replace_hold",
        exec_checks=("has_space",),
        postcondition=DELTA,
        false_postcondition=DELTA.replace(" - ", " + "),
        property_name="exact disjoint live/reserved-only deltas and strict partition capacity",
        domain="all machine counts and before/after participant hold classes",
        trust=("RoomShard supplies the participant's class from its live and reservation indexes",
               "pinned core checked usize arithmetic specifications"),
    ))
