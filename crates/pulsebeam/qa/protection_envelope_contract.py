"""Verify the media debit shared by Fabric's source, path and egress pacers."""

from checked_proof import Claim, require, run_claim


POST = "Some(ns) => ns as int == (bytes as int * 8_000_000_000 + bps as int - 1) / bps as int,"


def compose(leaf):
    signature = "pub(super) fn reserve(bps: u64, bytes: u64, debt: u128, burst: u128) -> Option<u128> {"
    require(leaf.count(signature) == 1, "missing unique charge transition")
    contract = """fn reserve(bps: u64, bytes: u64, debt: u128, burst: u128) -> (out: Option<u128>)
    ensures
        out.is_some() == (bps > 0 && debt as int + (bytes as int * 8_000_000_000 + bps as int - 1) / bps as int <= burst as int),
        match out {
            """ + POST + """
            None => true,
        },
    {"""
    return "use vstd::prelude::*;\nverus! {\n" + leaf.replace(signature, contract) + "}\n"


if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam:protection_envelope_numeric_proof",
        source_path="crates/pulsebeam-transport/src/dtls_srtp/srtp/wan/fabric/congestion/charge.rs",
        function="reserve",
        checked_arithmetic=("is_some", "from", "saturating_mul", "saturating_add", "saturating_sub", "checked_div"),
        postcondition=POST,
        false_postcondition=POST.replace("8_000_000_000", "7_000_000_000"),
        property_name="exact rounded IP serialization debit and bounded burst admission including outstanding debt",
        domain="all u64 IP byte counts and bit rates, u128 nanosecond debts and burst allowances",
        trust=(
            "the pacer supplies IP bytes including transport overhead and the current outstanding debt",
            "the driver injects only a function contract into the production arithmetic",
            "a reservation is not evidence of socket acceptance or delivery",
        ),
    ), compose=compose)
