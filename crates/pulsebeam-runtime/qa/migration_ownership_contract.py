"""Verify the executor's transferred future, permits and generation stamps."""

from checked_proof import Claim, run_claim


REGISTRATION = "(registered && worker == self.expected_worker())"

if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam-runtime:migration_ownership_proof",
        source_path="crates/pulsebeam-runtime/src/rt/migration_ownership.rs",
        function="Transit::install",
        exec_checks=(
            "MoveStamp::clone", "next_generation", "matches_move", "accepts_move",
            "Runnable::initial", "Runnable::stamp", "Runnable::future", "Runnable::future_mut",
            "Runnable::depart", "Runnable::retire", "Transit::route", "Transit::future_mut",
            "Transit::rollback", "Transit::target", "Transit::is_returning",
        ),
        source_attributes=("#[derive(Clone, Copy)]",),
        postcondition=REGISTRATION,
        false_postcondition="(worker == self.expected_worker())",
        property_name="affine move, registration-gated install, and generation fencing",
        domain="arbitrary service and worker IDs and generations, non-clone future and slot payloads",
        trust=("executor reserves each enqueued start identity before awaiting acknowledgement",
               "the start factory supplies the sole pinned future and its owned slot",
               "mailbox consumes the sent owner; failed send drops it",
               "attach/detach report actual native registration outcome; drop stops polling"),
    ))
