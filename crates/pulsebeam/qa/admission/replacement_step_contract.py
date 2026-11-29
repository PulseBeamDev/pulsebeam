"""Check the shipping publication cut and physical edits against replacement Commit."""

from checked_proof import Claim, require, run_claim

ADMISSION = "crates/pulsebeam/qa/admission/"
OWNERSHIP = "crates/pulsebeam/src/control/controller/ownership/"


def section(source, start, end):
    require(source.count(start) == source.count(end) == 1,
            f"missing or ambiguous composition boundary {start}")
    return start + source.split(start, 1)[1].split(end, 1)[0]


def compose(install, physical, lifecycle, relation, refinement):
    binding = "use super::physical_index::{Phase, Physical};"
    end = "} // verus!"
    require(install.count(binding) == install.count(end) == 1, "missing install composition marker")
    definitions = section(physical, "#[derive(Clone, Copy)]\npub(crate) enum Phase {",
                          "pub(crate) struct Slot<I> {")
    definitions += section(physical, "pub enum Edit<I> {", "pub enum Effect<T> {")
    definitions += section(physical, "enum Step<I> {", "pub(crate) struct Indexes<T, I> {")
    definitions += section(lifecycle, "fn succeeding_generation(", end)
    definitions += section(relation, "pub struct Domain {", "pub proof fn abort_after_retirement(").replace(
        "pub open spec fn step(", "pub open spec fn abstract_step(", 1)
    return install.replace(binding, "").split(end, 1)[0] + definitions + refinement + "\n}\n"


if __name__ == "__main__":
    postcondition = "Some(after) == abstract_step(d, before, Action::Commit)"
    run_claim(Claim(
        owner="//crates/pulsebeam:replacement_publication_refinement",
        source_path=OWNERSHIP + "install.rs",
        function="replacement_publish_refines_step",
        exec_checks=("Applied::target", "InstallObservation::applied", "InstallCut::for_attempt",
                     "InstallCut::ready", "confirm_rank", "Publication::target", "Publication::record",
                     "Published::into_target", "finish",
                     "matches_submitted", "Phase::clone", "Physical::clone", "step", "succeeding_generation"),
        proof_checks=("physical_lifecycle", "bind_reserves_and_submit_stutters",
                      "exact_retirement_clears_predecessor", "revoked_candidate_cancel"),
        source_attributes=("#[derive(Clone, Copy)]", "#[trigger]"),
        postcondition=postcondition,
        false_postcondition=postcondition.replace(" == ", " != "),
        property_name="exact selected applied receipt to publication refines Commit; reject and retry stutter at the publication cut",
        domain="one same-principal replacement with complete predecessor ACK history and current pinned peer cuts; arbitrary slot and install observations",
        trust=(
            "Bookkeeping supplies selected family and exact ticket/Incarnation slot from the same principal; exact physical removal precedes cancellation of that ticket and release of its pin",
            "the ACK and retirement refinements check exact batch observation and the completion-to-pin transition; async delivery and controller scheduling are outside this cut",
            "the scoped receiver belongs to the command; QUIC success means installation of that association; for RTC the verified code checks the shard-reported connection and transport",
            "peer pin history and the controller's external authorization and reservation queries are inputs; only the exact recovered rank comparison and receipt-selection/publication code are checked here",
            "registry application supplies its result to the exact publication token; registry and partition accounting, late result caching and rollback are outside this cut",
        ),
    ), fragments=(OWNERSHIP + "physical_index.rs", "crates/pulsebeam/src/control/lifecycle.rs",
                  ADMISSION + "replacement_relation.rs", ADMISSION + "replacement_step_refinement.rs"),
        compose=compose)
