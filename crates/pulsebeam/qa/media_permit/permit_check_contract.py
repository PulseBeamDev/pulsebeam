"""Verify the production Fabric demand transition."""

from checked_proof import Claim, run_claim


if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam:media_permit_admission_proof",
        source_path="crates/pulsebeam/src/cluster/fabric/demand/permit.rs",
        function="classify",
        exec_checks=("issued",),
        postcondition="action is Reselect <==> selection != 0 && current == Some((serial, primary, repair)),",
        false_postcondition="action is Reselect <==> selection != 0 && current == Some((serial, primary, 0)),",
        property_name="issued declaration range, zero withdrawal and exact live SSRC pair retention",
        domain="all u64 declaration IDs and high watermarks, u32 selections, primary and repair SSRCs",
        trust=("the live declaration lookup precedes mapping classification; the association checks the partition and rejects SSRC reuse",),
    ))
