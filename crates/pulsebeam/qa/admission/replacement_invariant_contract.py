"""Check initialization and arbitrary-step replacement safety in Verus."""

from checked_proof import Claim, run_claim


if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam:replacement_invariant_proof",
        source_path="crates/pulsebeam/qa/admission/replacement_relation.rs",
        function="replacement_induction",
        function_mode="proof",
        proof_checks=("abort_after_retirement",),
        source_attributes=("#[trigger]",),
        postcondition="replacement_safe(d, post),",
        false_postcondition="replacement_safe(d, post) && post.live.contains(post.current),",
        property_name="initialization, arbitrary-step preservation, and install retirement provenance",
        domain="one endpoint; arbitrary nonempty eligible peer, cutoff shard and candidate sets; unbounded natural attempt, revision and generation identities",
        trust=("pinned vstd Set and Map specifications", "authorized offer and matching issued cutoff outcomes are abstract inputs; no physical I/O or progress proof"),
    ))
