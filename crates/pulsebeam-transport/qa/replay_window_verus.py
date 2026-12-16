"""Bind the numeric refinement and prefix induction to the Rust transition."""

from checked_proof import Claim, require, run_claim

LEAF = "crates/pulsebeam-transport/src/dtls_srtp/srtp/replay_window.rs"
REFINEMENT = "crates/pulsebeam-transport/qa/replay_window_refinement.rs"
POST = "window.highest == history(first, counters@).0,"


def compose(leaf, refinement):
    signature = "fn accept(&mut self, index: u64) -> bool {"
    ordering_guard = 'debug_assert!(false, "replay index ordering changed");'
    require(leaf.count(signature) == 1 and leaf.count(ordering_guard) == 2,
            "missing exact transition contract injection points")
    annotated = leaf.replace("pub(super) ", "").replace(signature, """\
fn accept(&mut self, index: u64) -> (ok: bool)
        ensures machine_step(old(self).highest, old(self).bitmap, index,
                             final(self).highest, final(self).bitmap, ok),
    {""").replace(ordering_guard, "assert(false);")
    # Check the debug guards unconditionally. Erasing the contract and changing
    # these stronger guards back yields the same operational Rust body.
    return "use vstd::prelude::*;\n\nverus! {\n" + annotated + "\n" + refinement + "}\n"


if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam-transport:replay_window_refinement_proof",
        source_path=LEAF,
        function="refine_history",
        postcondition=POST,
        false_postcondition=POST.replace(" == ", " != "),
        property_name="exact decision, monotone highest, unchanged rejection and full history refinement for every prefix",
        domain="arbitrary u64 seed and finite slices of u64 counters; arbitrary represented histories for one step",
        trust=("pinned vstd prelude and checked_sub, set and slice specifications",
               "Rust transition with Verus contract injection and strengthened debug guards"),
        spec_checks=("history",),
        exec_checks=("ReplayWindow::accept", "ReplayWindow::fmt", "apply_history"),
        proof_checks=("shifted_mark", "single_mark", "inserted_mark", "initial_refinement", "step_refinement"),
        source_attributes=("#[derive(Debug)]", "#[trigger]"),
    ), fragments=(REFINEMENT,), compose=compose)
