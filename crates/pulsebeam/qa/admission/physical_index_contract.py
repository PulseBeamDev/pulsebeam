"""Prove the shipping physical slot, reverse-map and retirement-set transition."""

from pathlib import Path
import sys

from checked_proof import Claim, require, run_claim


STALE = "edit->Finish_0 != prior->Some_0.incarnation ==> next is Refused"
GHOST_LINT = "#[allow(clippy::unreachable)]"
GHOST_BINDINGS = (
    "let image = Ghost(Map::empty());",
    """let image = Ghost(match slot.physical {
        Some(p) => before.image@.insert(key, p),
        None => before.image@.remove(key),
    });""",
)

# Only capacity and reads escape verification. No adapter may update the
# membership of either index or any physical slot.
ADAPTERS = (
    """#[verifier::external]
    pub(crate) fn try_reserve(&mut self) -> Result<(), std::collections::TryReserveError> {
        self.reverse.try_reserve(1)
    }""",
    """#[verifier::external]
    pub(crate) fn next(&self) -> Option<&T> {
        self.queued.first()
    }""",
    """#[verifier::external]
    pub(crate) fn tickets(&self) -> impl Iterator<Item = &T> {
        self.reverse.values()
    }""",
    """#[verifier::external]
    #[cfg(test)]
    pub(crate) fn views(&self) -> (&HashMap<I, T>, &BTreeSet<T>) {
        (&self.reverse, &self.queued)
    }""",
)

if __name__ == "__main__":
    source = Path(sys.argv[sys.argv.index("--source") + 1]).read_text()
    text = "".join(source.split())
    require(text.count("#[verifier::external]") == len(ADAPTERS)
            and text.count("#[cfg(test)]") == 1
            and all(text.count("".join(adapter.split())) == 1 for adapter in ADAPTERS),
            "unaudited physical index adapter")
    require(text.count(GHOST_LINT) == len(GHOST_BINDINGS)
            and all(text.count(GHOST_LINT + "".join(binding.split())) == 1 for binding in GHOST_BINDINGS),
            "the Clippy exception must apply only to erased ghost constructors")
    run_claim(Claim(
        owner="//crates/pulsebeam:ownership_physical_index_proof",
        source_path="crates/pulsebeam/src/control/controller/ownership/physical_index.rs",
        function="step",
        postcondition=STALE,
        false_postcondition=STALE.replace("next is Refused", "next is Remove"),
        property_name="physical slots and both indices agree; an inexact receipt never earns the right to remove work",
        domain="all physical slots of the authority ticket ledger and all valid HashMap/BTreeSet states",
        trust=("pinned vstd HashMap, BTreeSet, and extensional map/set specifications",
               "lawful Incarnation Eq/Hash and Ticket Ord; cloning a Ticket preserves its key",
               "the authority adapter supplies the slot found by the exact ticket's principal and attempt key",
               "only the audited capacity and read adapters escape verification",
               "a physical identity includes a connection and generation-tagged transport address; the allocator must not recycle the full identity for a live receipt"),
        exec_checks=("Phase::clone", "Physical::clone", "Slot::empty", "Slot::from_state", "Slot::physical",
                     "Removal::into_ticket", "Indexes::new",
                     "Indexes::ticket", "Indexes::edit"),
        source_imports=("std::collections::{BTreeSet, HashMap}", "std::hash::Hash", "vstd::prelude::*", """{
    vstd::map::group_map_lemmas,
    vstd::set::group_set_lemmas,
    vstd::std_specs::hash::group_hash_axioms,
}"""),
        source_attributes=("#[derive(Clone, Copy)]", "#[trigger]", "#[verifier::external]", "#[cfg(test)]", GHOST_LINT),
    ))
