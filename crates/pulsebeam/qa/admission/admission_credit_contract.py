"""Verify the stable-erased admission credit decision used by the controller."""

from checked_proof import Claim, run_claim


POSTCONDITION = "&& bytes <= byte_limit && in_flight < in_flight_limit"

if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam:admission_credit_proof",
        source_path="crates/pulsebeam/src/control/controller/ownership/admission_credit.rs",
        function="admission_credit",
        spec_checks=("MAX_RESULT_BYTES",),
        postcondition=POSTCONDITION,
        false_postcondition=POSTCONDITION.replace("bytes <= byte_limit", "bytes < byte_limit"),
        property_name="exact admission credit and refusal",
        domain="all machine usize byte, in-flight and observed permit counts on the proof host",
        trust=("pinned vstd prelude", "pinned core usize::checked_add specification", "permit observation, not acquisition"),
    ))
