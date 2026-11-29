"""Prove the charge used by the controller and its result permit adapter."""

from checked_proof import Claim, run_claim


EXACT_CHARGE = "remaining as int == used as int - reserved as int + size as int"

if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam:result_credit_numeric_proof",
        source_path="crates/pulsebeam/src/control/controller/ownership/result/credit.rs",
        function="consume_reservation",
        postcondition=EXACT_CHARGE,
        # Demand one fewer byte only at a nonempty exact fill. The wrong
        # charge is representable even at used == reserved, so underflow
        # prevention alone would not distinguish it from the correct charge.
        false_postcondition=EXACT_CHARGE + " - (if size == reserved && size > 0 { 1int } else { 0int })",
        property_name="exact substitution of one reservation by the materialized byte charge and conservation at the permit split",
        domain="all usize charges, reservation sizes and logical immutable result lengths",
        trust=("Tokio owned permits acquire the requested count, split exactly and return their count on drop",
               "boxing the Vec preserves payload length; Arc drops the single credited allocation after the last owner",
               "bytes::Bytes::from_owner retains its owner through the last delivered reference",
               "logical byte counts only; not allocator capacity, RSS or OS memory guarantees",
               "ticket ledger supplies before/after pending counts; authority supplies the lengths of the actual inserted or removed cache objects"),
        exec_checks=("split_credit", "reconcile"),
        proof_checks=("one_pending",),
    ))
