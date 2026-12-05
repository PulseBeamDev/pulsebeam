"""Check the shipped ACK slot against the replacement relation's cutoff steps."""

from checked_proof import Claim, require, run_claim


ADMISSION = "crates/pulsebeam/qa/admission/"


def compose(ack, relation, refinement):
    domain = "pub struct Domain {"
    end = "pub proof fn abort_after_retirement("
    require(ack.rstrip().endswith("}") and relation.count(domain) == relation.count(end) == 1,
            "missing cutoff proof composition boundary")
    definitions = domain + relation.split(domain, 1)[1].split(end, 1)[0]
    return ack.rstrip()[:-1] + "\n" + definitions + refinement + "\n}\n"


if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam:replacement_ack_refinement",
        source_path="crates/pulsebeam/src/control/controller/cutoff/ack.rs",
        function="cutoff_ack_refines_step",
        function_mode="proof",
        exec_checks=("AckSlot::issue", "AckSlot::observe"),
        proof_checks=("cutoff_issue_refines_step", "retirement_waits_for_every_holder"),
        source_attributes=("#[trigger]",),
        postcondition=") == (endpoint == received_endpoint && requested_shard == received_shard",
        false_postcondition=") == (endpoint != received_endpoint && requested_shard == received_shard",
        property_name="issuance and exact one-shot ACK accounting against RequestCutoff and ObserveCutoff",
        domain="arbitrary safe batch, endpoint, attempt, incarnation, generation and frozen roster of pending permits and physical writers; positive and failed receipts",
        trust=(
            "the ticket's lawful value equality covers endpoint and attempt; the production cutoff key also compares incarnation, shard and generation",
            "the controller snapshots exact holders; an owner receipt covers its writer and producer fences, and shared permit drains are checked separately",
            "projection is local to a cutoff slot; no wall-clock, retry progress, or final-install refinement claim",
        ),
    ), fragments=(ADMISSION + "replacement_relation.rs", ADMISSION + "replacement_effect_refinement.rs"),
       compose=compose)
