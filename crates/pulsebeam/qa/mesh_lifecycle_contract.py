"""Verify the production Fabric topology transition."""

from checked_proof import Claim, run_claim


if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam:mesh_lifecycle_transition_proof",
        source_path="crates/pulsebeam/src/cluster/fabric/topology/version.rs",
        function="classify",
        exec_checks=("advance",),
        postcondition="action is Install <==> !local && (new.0 > old.0 || (new.0 == old.0 && new.1 > old.1)),",
        false_postcondition="action is Install <==> new.0 > old.0 || (new.0 == old.0 && new.1 > old.1),",
        property_name="strictly newer remote Links only, equal version consistency and checked serial advancement",
        domain="all u64 incarnation and serial pairs, ownership and snapshot equality outcomes",
        trust=("the region validates the sending session, owner and roster before comparing complete snapshots",),
    ))
