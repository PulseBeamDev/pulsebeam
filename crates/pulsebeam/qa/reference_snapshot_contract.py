"""Verify the production reference snapshot projection and calibrate its age fence."""

from checked_proof import Claim, run_claim


FRESH = "has_reference(result) ==> age < MAX_AGE_NS,"

if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam:reference_snapshot_numeric_proof",
        source_path="crates/pulsebeam/src/clock/reference/projection.rs",
        function="project",
        spec_checks=("MAX_AGE_NS", "SLEW_DIVISOR"),
        exec_checks=("checked_wall", "Discipline::clone", "Discipline::eq", "Discipline::fmt"),
        proof_checks=("monotonic", "qualified_interval"),
        source_attributes=("#[derive(Clone, Copy, Debug, PartialEq, Eq)]",),
        postcondition=FRESH,
        false_postcondition="has_reference(result) ==> age + 1 < MAX_AGE_NS,",
        property_name="checked monotone wall projection, exact qualification, aged uncertainty and expiry",
        domain="all i64 elapsed ages, wall coordinates and corrections; every discipline and optional u64 error",
        trust=(
            "pinned vstd primitive checked and saturating arithmetic specifications",
            "Snapshot::at maps Instant and Duration to checked elapsed nanoseconds and copies the typed wall result",
            "physical interval coverage assumes a calibrated bound at the unslewed target and bounded clock drift",
            "host clock, calibration evidence and UTC policy are premises, not a global synchronization guarantee",
        ),
    ))
