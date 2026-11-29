"""Verify the shipped directed-window funding decision and calibrate wire cost."""

from checked_proof import Claim, run_claim


EXACT_DEBIT = "out.credit as int == self.replenished(now) - (protected_udp_bytes as int + 48) * 8_000_000_000"

if __name__ == "__main__":
    run_claim(Claim(
        owner="//crates/pulsebeam:protection_envelope_numeric_proof",
        source_path="crates/pulsebeam/src/link/wan_host/egress/protection.rs",
        function="Envelope::funding",
        postcondition=EXACT_DEBIT,
        false_postcondition=EXACT_DEBIT.replace("+ 48", "+ 40"),
        property_name="exact complete IPv6 plus UDP plus protected payload debit, capped rate accrual and strict deadline",
        domain="all u128 socket-clock ticks and balances, u64 reserved rates and u32 datagram lengths",
        trust=(
            "socket owner supplies monotone relative nanoseconds and the earlier packet and route deadline",
            "protected length is Prepared::wire_len, anchored by the WAN wire-size owner witness",
            "one socket owner selects the exact directed window (binding and descriptor) and installs once",
            "the owner applies the quote only at accepted or uncertain submission before the next quote",
            "credit is not evidence of a fresh path, media departure or receipt",
        ),
        spec_checks=("UDP_IPV6_BYTES", "NANOBITS_PER_BYTE"),
        exec_checks=("wire_cost", "Envelope::new", "Envelope::rate", "Envelope::available"),
    ))
