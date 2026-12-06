"""Prove conservation on the stable-erased controller ticket ledger."""

from pathlib import Path
import sys

from checked_proof import Claim, require, run_claim


PENDING = "self.pending_credit() as int == self.pending_total()"
GHOST_LINT = "#[allow(clippy::unreachable)]"

# vstd does not specify these specific HashMap calls. Allow only the exact
# payload projections and capacity-only operation at this boundary.
FRAME_ADAPTERS = (
    """#[verifier::external]
    pub(crate) fn record_data_mut(&mut self, principal: &P) -> Option<&mut R> {
        self.records.get_mut(principal).map(|record| &mut record.data)
    }""",
    """#[verifier::external]
    pub(crate) fn work_data_mut(&mut self, principal: &P, key: &K) -> Option<&mut W> {
        self.records.get_mut(principal)?.work.get_mut(key).map(|work| &mut work.data)
    }""",
    """#[verifier::external]
    pub(crate) fn reserve_work(&mut self, principal: &P) -> bool {
        self.records.get_mut(principal).is_some_and(|record| record.work.try_reserve(1).is_ok())
    }""",
)


def check_frame(source):
    text = "".join(source.split())
    require(text.count("#[verifier::external]") == len(FRAME_ADAPTERS)
            and all(text.count("".join(adapter.split())) == 1 for adapter in FRAME_ADAPTERS),
            "unaudited ticket ledger payload or capacity adapter")
    require(text.count(GHOST_LINT) == 1
            and GHOST_LINT + "letsnapshot=Ghost(pre);" in text,
            "the Clippy exception must apply only to the erased ghost constructor")


def compose_ledger(source):
    module = "pub(crate) mod retirement;\n"
    require(source.count(module) == 1, "missing retirement proof boundary")
    return source.replace(module, "")


if __name__ == "__main__":
    check_frame(Path(sys.argv[sys.argv.index("--source") + 1]).read_text())
    run_claim(Claim(
        owner="//crates/pulsebeam:ticket_ledger_proof",
        source_path="crates/pulsebeam/src/control/controller/ownership/ticket_ledger.rs",
        function="Ledger::conservation",
        function_mode="proof",
        postcondition=PENDING,
        false_postcondition=PENDING + " + 1",
        property_name="arbitrary history conservation of fresh slots, pending work and principal-local pins",
        domain="all finite histories of the controller's logical ticket ledger, lawful keys, all usize balances",
        trust=("pinned vstd HashMap, finite sets/maps, array and integer specifications",
               "controller PrincipalKey and attempt Eq/Hash obey the key laws",
               "audited payload borrows and capacity reserve preserve membership and accounting fields",
               "clock selection, receipt validity, physical install and allocation are outside this claim"),
        spec_checks=("FRESH_PER_PRINCIPAL",),
        exec_checks=("lookup", "remove", "insert", "count", "Work::pending", "Work::waiters",
                     "Record::new", "Record::pins", "Record::fresh_slots", "Record::work", "Record::works",
                     "Record::apply", "Record::retain_fresh", "Record::update_work", "Record::insert_work",
                     "Ledger::new", "Ledger::fresh", "Ledger::in_flight", "Ledger::records",
                     "Ledger::record", "Ledger::apply", "Ledger::replace"),
        proof_checks=("sum_empty", "sum_insert", "sum_frame", "sum_nonnegative", "total_empty",
                      "total_edit", "total_bounds", "total_frame"),
        source_imports=("std::collections::HashMap", "std::hash::Hash", "vstd::prelude::*", """{
    vstd::std_specs::hash::group_hash_axioms,
    vstd::map::group_map_lemmas,
    vstd::set::group_set_lemmas,
    vstd::iset::group_iset_lemmas,
}"""),
        source_attributes=("#[trigger]", "#[verifier::external]", GHOST_LINT),
    ), compose=compose_ledger)
