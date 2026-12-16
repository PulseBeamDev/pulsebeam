"""Refine typed retirement from the physical index through the authority ledger."""

from checked_proof import Claim, require, run_claim

ADMISSION = "crates/pulsebeam/qa/admission/"
CONTROLLER = "crates/pulsebeam/src/control/controller/"
OWNERSHIP = CONTROLLER + "ownership/"


def body(source):
    start = "\nverus! {\n"
    require(source.count(start) == 1, "missing Verus composition boundary")
    text = source.split(start, 1)[1].removesuffix("// verus!\n").rstrip()
    require(text.endswith("}"), "missing end of Verus fragment")
    return text[:-1]


def omit(text, start, end):
    require(text.count(start) == text.count(end) == 1, f"missing or ambiguous boundary: {start}")
    first, rest = text.split(start, 1)
    return first + end + rest.split(end, 1)[1]


def compose(retirement, ledger, physical, install, relation, cutoff, authority, bookkeeping, refinement):
    # Bind the dependency-light checked core to its synchronous controller call
    # sites. Result-byte and timer housekeeping are outside the refinement.
    for text, expressions in (
        (cutoff, ("success &= accepted;", "Completion::new(ticket, incarnation, generation, success)",
                  "authority.apply_retirement(self, now)")),
        (authority, ("let removed = self.book.finish_retirement(&completion)?;",
                     "self.after_removal(&completion.ticket.principal, now);",
                     "retirement::install_cut(record, self.book.ticket(&incarnation), ticket, selected)")),
        (bookkeeping, ("let work = completion.finish_retirement(&mut self.ledger, &mut self.indexes)?;",
                       "self.release_removed(&completion.ticket, before, work);")),
    ):
        for expression in expressions:
            require(text.count(expression) == 1, f"retirement wiring changed: {expression}")

    ledger = omit(body(ledger), "    // These three adapters", "    pub(crate) fn apply(&mut self, principal:")
    physical = omit(body(physical), "\nbroadcast use {", "#[derive(Clone, Copy)]\npub(crate) enum Phase")
    physical = omit(physical, "    #[verifier::external]\n    pub(crate) fn try_reserve", "    pub(crate) fn edit(")
    relation = body(relation).split("pub struct Domain {", 1)[1].split("pub proof fn abort_after_retirement(", 1)[0]
    relation = relation.replace("pub open spec fn step(", "pub open spec fn abstract_step(", 1)
    return ("use std::collections::{BTreeSet, HashMap};\nuse std::hash::Hash;\nuse vstd::prelude::*;\nverus! {\n"
            + ledger + physical + body(install) + "pub struct Domain {" + relation
            + body(retirement) + refinement + "\n}\n")


if __name__ == "__main__":
    proposition = "cut_ready == (released && selected == Some(candidate_key))"
    run_claim(Claim(
        owner="//crates/pulsebeam:replacement_retirement_refinement",
        source_path=OWNERSHIP + "ticket_ledger/retirement.rs",
        function="replacement_retirement_refines_step",
        exec_checks=(
            "lookup", "remove", "insert", "count", "Work::pending",
            "Record::new", "Record::pins", "Record::fresh_slots", "Record::work", "Record::works",
            "Record::apply", "Record::retain_fresh", "Record::update_work", "Record::insert_work", "Ledger::new", "Ledger::fresh",
            "Ledger::in_flight", "Ledger::records", "Ledger::record", "Ledger::apply", "Ledger::replace",
            "Phase::clone", "Physical::clone", "Slot::empty", "Slot::from_state", "Slot::physical",
            "Removal::into_ticket", "Indexes::new", "Indexes::ticket", "Indexes::edit", "step",
            "Applied::target", "InstallObservation::applied", "InstallCut::for_attempt", "InstallCut::ready",
            "confirm_rank", "Publication::target", "Publication::record", "Published::into_target",
            "finish", "matches_submitted", "Ticket::clone", "Ticket::fmt", "Ticket::eq",
            "Ticket::assert_fields_are_eq", "Ticket::cmp", "Ticket::partial_cmp",
            "PhysicalWork::physical", "Completion::new", "Completion::fmt",
            "Completion::finish_retirement", "Ledger::store_failed", "install_cut",
        ),
        proof_checks=("Ledger::conservation", "sum_empty", "sum_insert", "sum_frame", "sum_nonnegative",
                      "total_empty", "total_edit", "total_bounds", "total_frame"),
        spec_checks=("FRESH_PER_PRINCIPAL",),
        source_imports=("std::collections::{BTreeSet, HashMap}", "std::hash::Hash", "vstd::prelude::*", """{
    vstd::std_specs::hash::group_hash_axioms,
    vstd::map::group_map_lemmas,
    vstd::set::group_set_lemmas,
    vstd::iset::group_iset_lemmas,
}"""),
        source_attributes=("#[derive(Clone, Copy)]", "#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]",
                           "#[derive(Debug)]", "#[trigger]", "#[allow(clippy::unreachable)]"),
        postcondition=proposition,
        false_postcondition=proposition.replace("released &&", "!released &&"),
        property_name="exact successful cutoff completion removes only its predecessor pin and enables only the sole selected candidate cut",
        domain="lawful principal, attempt and incarnation identities; a same-principal candidate and predecessor, arbitrary completion for that principal, arbitrary unrelated records",
        trust=(
            "the unchanged ACK proof and controller writer order supply the exact batch history for typed Completion; one controller consumes the batch before retry, not a reissued same-incarnation completion",
            "the ledger slot and physical index agree on the addressed ticket; runtime Eq, Hash, Ord and Clone obey their key laws",
            "selection comes from the unexpired current family; peer revalidation, result/cache byte release, deadline housekeeping and external installation/publication are outside this cut",
        ),
    ), fragments=(OWNERSHIP + "ticket_ledger.rs", OWNERSHIP + "physical_index.rs", OWNERSHIP + "install.rs",
                  ADMISSION + "replacement_relation.rs", CONTROLLER + "cutoff.rs", CONTROLLER + "ownership.rs",
                  OWNERSHIP + "bookkeeping.rs", ADMISSION + "replacement_retirement_refinement.rs"),
        compose=compose)
