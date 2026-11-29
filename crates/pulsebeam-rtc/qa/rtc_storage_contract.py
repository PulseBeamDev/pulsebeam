"""Check the shipping replacement arithmetic for declaration and guard budgets."""

from checked_proof import Claim, require, run_claim


SOURCE = "crates/pulsebeam-rtc/src/rtp_config/storage/reservation.rs"
TOTAL = "(current as int - removed as int + added as int)"
FIT = f"result is Some <==> (removed <= current && {TOTAL} <= limit as int),"


def compose(source):
    signature = ") -> Option<usize> {"
    require(source.count(signature) == 1, "unexpected reservation signature")
    contract = f"""\
) -> (result: Option<usize>)
    ensures
        {FIT}
        match result {{ Some(used) => used as int == {TOTAL}, None => true }},
{{"""
    return "use vstd::prelude::*;\nverus! {\n" + source.replace(signature, contract) + "}\n"


if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam-rtc:rtc_storage_reservation_proof",
        source_path=SOURCE,
        function="reserve_replacement",
        checked_arithmetic=("checked_sub", "checked_add"),
        postcondition=FIT,
        false_postcondition=FIT.replace("<= limit as int", "< limit as int"),
        property_name="exact retained-plus-added admission including exact fill and refusal on underflow or overflow",
        domain="all target-width usize budgets, committed charges, releases and additions",
        trust=(
            "The config owner measures the runtime objects before projecting the delta into this kernel.",
            "Issued identities pass zero releases and the floor of bytes divided by tuple size as their slot limit.",
            "The kernel neither owns allocations nor commits a staged update. Lifecycle and replay fences are separate owner witnesses.",
        ),
    ), compose=compose)
