"""Check the shipped decision leaves within the resource-row transition proof."""

import re

from checked_proof import Claim, require, run_claim


PACKAGE = "agents/pulsebeam-agent-core/"
CONTRACTS = {
    "session_matches": "result == (open && current == observed)",
    "completion_matches": "result == (open && generation == observed_generation && operation == observed_operation)",
    "credit_preparation": "result == (current && needed && prepared)",
    "evaluation_covers": "result == (evaluated >= sent)",
    "credit_installed": "result == (!retiring && evaluated >= sent && installed && accepted_enabled)",
}


def compose(leaf, transitions):
    for function, condition in CONTRACTS.items():
        signature = rf"(fn {function}\([^{{]*?\)) -> bool \{{"
        leaf, count = re.subn(signature, rf"\1 -> (result: bool) ensures {condition}, {{", leaf)
        require(count == 1, f"missing or ambiguous production decision: {function}")
    return f"use vstd::prelude::*;\nverus! {{\n{leaf}\n{transitions}\n}}\n"


if __name__ == "__main__":
    run_claim(Claim(
        owner="//agents/pulsebeam-agent-core:session_effect_transition_proof",
        source_path=PACKAGE + "src/session_effect.rs",
        function="session_effect_step",
        exec_checks=(
            *CONTRACTS, "same_target", "has_exposure", "clear", "reached_completions", "reached_signaling",
            "Work::clone", "Proposal::clone", "Row::clone", "Decision::clone", "Event::clone",
        ),
        proof_checks=("stable_rank", "spend_repair_budget", "partial_frame"),
        source_attributes=("#[derive(Clone, Copy)]",),
        postcondition="if !matches_work(row, generation, operation) { next == row }",
        false_postcondition="if !matches_work(row, generation, operation) { next == row && next.work.is_none() }",
        property_name="generation and operation fences, installation credit, partial/coalesced evaluation, cutoff and stable repair descent",
        domain="unbounded sequences of projected resource transitions; representable fresh generation, operation and wire revision IDs",
        trust=(
            "typed Agent and NativeState unit witnesses cover the projection adapters; the complete host event loop and wire codec are not deduced",
            "server Registry::get_incarnation and ownership ledger provide matching admitted session and owner; the wire owner supplies the exact resource reference and ordered evaluation revision",
            "ordinary rejection preserves previous acceptance and does not itself install work; independent execution updates and resource retirement are separate observations",
            "the retirement barrier supplies settled exact-incarnation cleanup; cutoff fences credit, not cached display state or remote delivery or deletion",
            "stable authorized repair serves useful current work or reports explicit failure; arbitrary delay, absent replies, repeated retries and renewed intent are outside the progress premise",
        ),
    ), fragments=(PACKAGE + "qa/session_effect_proof.rs",), compose=compose)
