"""Qualify the pinned verifier and stable erasure of a proof fixture."""

from checked_proof import Claim, run_claim


POSTCONDITION = "total as int == used as int + charge as int && total <= limit"

if __name__ == "__main__":
    run_claim(Claim(
        owner="//tools:verus_host_contract",
        source_path="tools/verus/host_proof.rs",
        function="bounded_add",
        postcondition=POSTCONDITION,
        false_postcondition=POSTCONDITION.replace("total <= limit", "total < limit"),
        property_name="bounded sum postcondition",
        domain="all u64 used, charge and limit inputs",
        trust=("pinned vstd prelude", "pinned core u64::checked_add specification"),
        qualify_host=True,
    ))
