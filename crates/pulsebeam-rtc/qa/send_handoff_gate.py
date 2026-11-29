"""Run exact local Rust owner witnesses and issue a receipt only after each runs."""

import hashlib
import os
from pathlib import Path
import platform
import re
import subprocess
import sys
from time import monotonic_ns

from proof_receipt import proof_identity, write_receipt


OWNER = "//crates/pulsebeam-rtc:send_handoff_proof"
WITNESSES = {
    "//crates/pulsebeam-rtc:unit_tests": (
        "connection::send_handoff::transmit_commit_survives_local_loss_and_queue_discard",
        "connection::send_handoff::declined_or_cancelled_protection_gets_no_send_credit",
        "connection::send_handoff::backpressure_preserves_both_caller_write_and_queued_index",
        "connection::tests::secure_transport_history_admission_precedes_crypto_commit",
        "egress::tests::rejected_protected_primary_leaves_a_hole_without_repair_credit",
        "egress::tests::same_route_hint_and_queue_changes_preserve_spent_pacer_service",
    ),
    "//crates/pulsebeam-transport:unit_tests": (
        "dtls_srtp::output::tests::actual_packet_capacity_and_staged_backing_fit_before_commit",
    ),
}


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def main():
    owners = dict(zip(WITNESSES, (Path(arg).resolve() for arg in sys.argv[1:]), strict=True))
    output = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    start = monotonic_ns()
    with (output / "owner_witnesses.log").open("x", encoding="utf-8") as log:
        for owner, binary in owners.items():
            for case in WITNESSES[owner]:
                result = subprocess.run(
                    [binary, "--exact", case, "--test-threads=1"],
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    timeout=15,
                    check=False,
                )
                trace = f"{owner} {case}\n{result.stdout}"
                print(trace, flush=True)
                log.write(trace)
                if result.returncode or not re.search(
                    rf"^test {re.escape(case)} \.\.\. ok$", result.stdout, re.M
                ) or not re.search(
                    r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", result.stdout, re.M
                ):
                    raise SystemExit(f"expected exactly one reached and passing Rust witness: {case}")
    properties = tuple(case for cases in WITNESSES.values() for case in cases)
    identity = proof_identity(
        owner=OWNER,
        engine="rust-libtest-local-send-transitions",
        sources={
            Path(__file__).name: sha256(Path(__file__)),
            **{label: sha256(binary) for label, binary in owners.items()},
        },
        features=("dtls-srtp", "test-utils", "exact-owner-witnesses"),
        tools={"python": platform.python_version(), "rust-libtest": "embedded in owner binaries"},
        properties=properties,
    )
    write_receipt(
        output,
        identity,
        domain=("Finite local original-RTP send traces: immediate/deferred commit, write/output/history "
                "refusal, wrong/duplicate disposition, scoped discard, stale path, and wire wrap."),
        trust=(
            "Admitted direct UDP path and exported SRTP keys are premises. No ICE or DTLS traffic.",
            "Caller serializes handoff disposition and never reuses an admitted primary index.",
            "Acceptance is only a local commit; no socket, remote delivery, or interoperability claim.",
        ),
        cost={"witnesses": len(properties), "elapsed_ms": (monotonic_ns() - start) // 1_000_000},
    )
    print(f"{OWNER} receipt {sha256(output / 'proof_receipt.json')}")


if __name__ == "__main__":
    main()
