"""Verify the production regional generation-floor transition and write fence."""

from checked_proof import Claim, run_claim


DURABILITY = "(ready is Some) == (result is Synced)"

if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam:regional_floor_proof",
        source_path="crates/pulsebeam/src/cluster/generation_floor_transition.rs",
        function="PendingWrite::complete",
        exec_checks=("decide", "begin", "PendingWrite::image",
                     "Source::clone", "Floor::clone", "Observation::clone"),
        source_imports=("std::collections::BTreeMap", "vstd::prelude::*"),
        source_attributes=("#[derive(Clone, Copy)]",),
        postcondition=DURABILITY,
        false_postcondition="(ready is Some)",
        property_name="monotone scoped floor and durability-gated admission",
        domain="arbitrary enrolled slot and generation, exact 32-byte pin, durable success or uncertainty",
        trust=("vstd BTreeMap, ordering, Option and array equality specifications",
               "NodeId Ord coincides with identity; validated enrollment and nonzero generation projection",
               "adapter reports success only after file sync, rename, and directory sync"),
    ))
