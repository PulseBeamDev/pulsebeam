"""Check the shipping install predicates and physical edits against replacement Commit."""

from checked_proof import Claim, require, run_claim

ADMISSION = "crates/pulsebeam/qa/admission/"
OWNERSHIP = "crates/pulsebeam/src/control/controller/ownership/"


def section(source, start, end):
    require(source.count(start) == source.count(end) == 1,
            f"missing or ambiguous composition boundary {start}")
    return start + source.split(start, 1)[1].split(end, 1)[0]


def compose(install, physical, relation, refinement):
    binding = "use super::physical_index::{Phase, Physical};"
    end = "} // verus!"
    require(install.count(binding) == install.count(end) == 1, "missing install composition marker")
    definitions = section(physical, "#[derive(Clone, Copy)]\npub(crate) enum Phase {",
                          "pub(crate) struct Slot<I> {")
    definitions += section(physical, "pub enum Edit<I> {", "pub enum Effect<T> {")
    definitions += section(physical, "enum Step<I> {", "fn step<I: Copy + Eq>(")
    definitions += section(relation, "pub struct Domain {", "pub proof fn abort_after_retirement(")
    return install.replace(binding, "").split(end, 1)[0] + definitions + refinement + "\n}\n"


if __name__ == "__main__":
    postcondition = "== (step(d, s, Action::Commit).is_some() && ticket == selected(s, p)"
    run_claim(Claim(
        owner="//crates/pulsebeam:replacement_step_proof",
        source_path=OWNERSHIP + "install.rs",
        function="replacement_install_refines_step",
        function_mode="proof",
        exec_checks=("InstallObservation::installed", "matches_submitted", "Phase::clone", "Physical::clone"),
        proof_checks=("bind_submit_slot",),
        source_attributes=("#[derive(Clone, Copy)]", "#[trigger]"),
        postcondition=postcondition,
        false_postcondition=postcondition.replace("is_some()", "is_none()"),
        property_name="exact bound and submitted slot, applied installation, and rechecked retirement refine replacement Commit",
        domain="arbitrary safe abstract replacement state; all slot phases, structural receipts and both command outcomes",
        trust=(
            "Bookkeeping uses the separately checked physical_index state change and supplies the exact controller ticket's slot",
            "controller reservation/revalidation and completed predecessor cutoff project to rechecked and retired; these adapters are not verified here",
            "the scoped receiver is captured from its command; QUIC success is from installation of that association; RTC also checks the shard-reported connection and transport incarnation",
            "candidate install and logical publication are different steps; an RTC preparation alone is not installation",
        ),
    ), fragments=(OWNERSHIP + "physical_index.rs", ADMISSION + "replacement_relation.rs",
                  ADMISSION + "replacement_step_refinement.rs"), compose=compose)
