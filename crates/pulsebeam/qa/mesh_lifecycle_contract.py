"""Verify the production route replacement and standby filter decisions."""

from checked_proof import Claim, run_claim


SWITCH = "action is Switch <==> !same_path && (!active_valid || mature(preferred_age_s)),"

if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam:mesh_lifecycle_transition_proof",
        source_path="crates/pulsebeam/src/cluster/mesh/lifecycle.rs",
        function="route_action",
        spec_checks=("HOLD_SECONDS",),
        exec_checks=("standby_admits",),
        proof_checks=("standby_path",),
        source_attributes=(
            "#[trigger]",
            '#[allow(clippy::indexing_slicing, reason = "Verus proves the relay index is in bounds")]',
        ),
        postcondition=SWITCH,
        false_postcondition=SWITCH.replace("mature(preferred_age_s)", "preferred_age_s.is_some()"),
        property_name="one-second live-route hold and disjoint nonduplicate standby paths",
        domain="all ages and route observations, and arbitrary finite relay lists and admissible paths",
        trust=(
            "candidate equality and elapsed whole seconds come from the actual observed path and monotonic Instant",
            "reconciliation cannot observe preference changes between samples",
            "the verified shortest-path search uses the edge filter and Graph has one exact Member per NodeId",
        ),
    ))
