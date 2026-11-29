"""Require the frozen set of transient RTC resource lifecycle witnesses."""

import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys

from tools.proof_receipt import candidate_sha256, proof_identity, require, write_receipt


OWNER = "//crates/pulsebeam-rtc:resource_lifecycle_witnesses"
WITNESSES = {
    "unit_tests": (
        "connection::send_handoff::pending_handoff_holds_media_charge_until_abort",
        "egress::tests::fir_and_shared_mid_reservations_survive_pause_and_retirement",
        "egress::tests::original_workspace_follows_blocked_pending_retained_and_shutdown_ownership",
        "egress::tests::queue_and_extension_backing_admission_is_atomic_and_follows_actual_capacity",
        "egress::tests::receiver_progress_is_sender_associated_bounded_and_wrap_safe",
        "ingress::tests::queued_rtp_backing_is_charged_until_event_transfer_or_retirement_drain",
    ),
    "resource_bounds": (
        "media_queue_admission_is_exact_and_preserves_ownership_and_index_on_retry",
    ),
}


def main():
    binaries = dict(zip(WITNESSES, (Path(arg).absolute() for arg in sys.argv[1:]), strict=True))
    for owner, cases in WITNESSES.items():
        run = subprocess.run(
            [binaries[owner], "--exact", "--test-threads=1", *cases],
            capture_output=True, text=True, timeout=30, check=False,
        )
        print(run.stdout + run.stderr, end="", flush=True)
        reached = re.findall(r"^test (.+) \.\.\. ok$", run.stdout, re.M)
        require(run.returncode == 0 and sorted(reached) == sorted(cases),
                f"{owner}: expected each lifecycle witness to pass exactly once")

    cases = tuple(case for group in WITNESSES.values() for case in group)
    sources = {}
    for name, path in {"driver": Path(__file__), **binaries}.items():
        with path.open("rb") as stream:
            sources[name] = hashlib.file_digest(stream, "sha256").hexdigest()
    identity = proof_identity(
        owner=OWNER, engine="rust-libtest-rtc-resource-lifecycle", sources=sources,
        features=("exact-admission", "coalescing", "pending-charge", "terminal-reclamation"),
        tools={"rust-libtest": "embedded in Bazel Rust test binaries"}, properties=cases,
    )
    write_receipt(
        Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]), identity,
        domain="Representative RTC ingress event, egress notification, queued primary and adapter handoff lifecycles.",
        trust=(
            "These are concrete local traces, not quantified bounds over all RTC work or peer histories.",
            "Payload credit and measured owner backing are separate ledgers, not process memory or allocator usage.",
            "An adapter-owned transmit or caller-owned event can outlive the owner's charge; no socket delivery is claimed.",
            "The Bazel suite separately checks existing service, SCTP, feedback and configuration owners.",
        ),
        cost={"witnesses": len(cases)},
    )
    print(f"{OWNER} candidate_sha256={candidate_sha256(identity)}")


if __name__ == "__main__":
    main()
