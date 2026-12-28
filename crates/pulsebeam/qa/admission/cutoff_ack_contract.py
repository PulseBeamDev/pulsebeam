"""Verify exact one-shot ACK accounting on the production cutoff slot."""

from checked_proof import Claim, run_claim


if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam:cutoff_ack_proof",
        source_path="crates/pulsebeam/src/control/controller/cutoff/ack.rs",
        function="AckSlot::observe",
        exec_checks=("AckSlot::issue",),
        postcondition="old(self).outstanding() && result.is_none()",
        false_postcondition="old(self).outstanding() && result.is_some()",
        property_name="one-shot observation consumes only an exact issued key",
        domain="arbitrary issued and received keys, both positive and failed receipts",
        trust=("lawful key equality; the controller binds each oneshot to an exact socket or endpoint operation",),
    ))
