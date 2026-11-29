"""Check the staged admission predicate used by production media branches."""

from checked_proof import Claim, run_claim


if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam:media_permit_admission_proof",
        source_path="crates/pulsebeam/src/control/controller/regional_routing/media_permit/permit_check.rs",
        function="permit_check",
        exec_checks=("path_header", "PathHeader::check", "live_interval", "LiveInterval::clone"),
        source_attributes=("#[derive(Clone, Copy)]",),
        postcondition="(result is Some) == (signed is Some && signed->Some_0.2),",
        false_postcondition="(result is Some) == (signed is Some),",
        property_name="exact admission and remaining lease time after the checked path and signed window",
        domain="all visited counts, hop budgets, timestamps, and decoded admission facts",
        trust=(
            "regional forwarding supplies the current downstream edge",
            "Member equality and RegionTree supply simple, adjacent paths directed toward the origin",
            "media_permit decodes and binds the source to the descriptor, origin and tree; pinned crypto primitives",
            "WanSourceWindow::matches_ack compares the signed window fields, not the hop-local SSRC",
        ),
    ))
