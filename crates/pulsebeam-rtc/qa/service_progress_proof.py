"""Check RTC owner service bounds and a native coexistence trace."""

import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys

from tools.proof_receipt import proof_identity, require, write_receipt


OWNER = "//crates/pulsebeam-rtc:service_progress_proof"
WITNESSES = {
    "unit_tests": (
        "scheduler::tests::scheduler_keeps_sctp_and_rtp_lanes_progressing",
        "scheduler::tests::scheduler_serves_backlogged_senders_without_target_weights",
        "connection::tests::retired_sender_cleanup_progresses_without_transport_send_readiness",
        "ingress::tests::retirement_fences_queued_delivery_and_reclaims_receiver_without_rid_reassociation",
        "sctp::tests::stopped_association_reclaims_pending_installations_in_bounded_turns",
    ),
    "datachannels": ("packet_channels_and_rtp_share_service_without_cross_accounting_starvation",),
    "connection_lifecycle": ("graceful_close_is_idempotent_and_honors_an_immediate_deadline",),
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
                f"{owner}: expected each service witness to pass exactly once")

    cases = tuple(case for group in WITNESSES.values() for case in group)
    sources = {}
    for name, path in {"driver": Path(__file__), **binaries}.items():
        with path.open("rb") as stream:
            sources[name] = hashlib.file_digest(stream, "sha256").hexdigest()
    identity = proof_identity(
        owner=OWNER, engine="rust-libtest-rtc-service", sources=sources,
        features=("bounded-owner-work", "native-virtual-time", "zero-progress-media-handoff"),
        tools={"rust-libtest": "embedded in Bazel Rust test binaries"}, properties=cases,
    )
    write_receipt(
        Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]), identity,
        domain="Bounded sender, event and termination witnesses plus native RTP and sustained packet-channel SCTP over a simulated path.",
        trust=(
            "Fair calls and an accepting sink after finite local media refusals; no progress promised with withheld peer credit.",
            "Refusals are delivered at the RTC adapter handoff, not a kernel socket or remote-delivery claim.",
        ),
        cost={"witnesses": len(cases)},
    )


if __name__ == "__main__":
    main()
