"""Prove the exact boundary of the production node connection check."""

from checked_proof import Claim, run_claim


BOUNDARY = "(installed as int + pending as int + retiring as int) < max as int"

if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam:node_connection_capacity",
        source_path="crates/pulsebeam/src/control/controller/capacity.rs",
        function="allows_connection",
        postcondition=BOUNDARY,
        false_postcondition=BOUNDARY.replace(" < ", " <= "),
        property_name="one more physical connection fits iff the current sum is below the cap",
        domain="all machine usize installed, pending, retiring and optional limit inputs",
        trust=("actor projection from disjoint ownership stores", "pinned core usize::checked_add specification"),
    ))
