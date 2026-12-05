"""Verify the shared native and simulated runnable ownership transitions."""

from checked_proof import Claim, require, run_claim


BOOTSTRAP = "crates/pulsebeam-runtime/src/rt/migration_bootstrap.rs"
BOOTSTRAP_HEADER = "use super::Runnable;\nuse vstd::prelude::*;\n\nverus! {\n"
REGISTRATION = "(registered && worker == self.expected_worker())"

def compose(ownership, bootstrap):
    # Audit the common start constructor in the same proof as the transfer relation.
    require(ownership.endswith("}\n") and bootstrap.startswith(BOOTSTRAP_HEADER)
            and bootstrap.endswith("}\n"), "unexpected migration proof fragment")
    return ownership[:-2] + bootstrap[len(BOOTSTRAP_HEADER):]


if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam-runtime:migration_ownership_proof",
        source_path="crates/pulsebeam-runtime/src/rt/migration_ownership.rs",
        function="Transit::install",
        exec_checks=(
            "MoveStamp::clone", "next_generation", "matches_move", "in_frozen_frontier", "accepts_move",
            "Runnable::initial", "Runnable::stamp", "Runnable::future", "Runnable::future_mut",
            "Runnable::depart", "Runnable::retire", "Transit::route", "Transit::future_mut",
            "Transit::rollback", "Transit::target", "Transit::is_returning",
        ),
        source_attributes=("#[derive(Clone, Copy)]",),
        postcondition=REGISTRATION,
        false_postcondition="(worker == self.expected_worker())",
        property_name="affine move, registration-gated install, exact attempts, and frozen sequence membership",
        domain="arbitrary runnable and worker IDs and generations, non-clone owner and slot payloads",
        trust=("executor reserves each enqueued start identity before awaiting acknowledgement",
               "the start factory supplies the sole pinned owner and its owned slot",
               "the same worker loop owns polling on native and simulated workers",
               "mailbox consumes the sent owner; failed send drops it",
               "detach clears runtime-affine waits; attach reports whether polling can resume",
               "production synchronizes sequence assignment and frontier capture with the port registry lock",
               "affine port tickets settle only after the held input or write is disposed"),
    ), fragments=(BOOTSTRAP,), compose=compose)
