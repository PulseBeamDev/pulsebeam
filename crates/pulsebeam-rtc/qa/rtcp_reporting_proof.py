"""Require each RTCP wire or consumption witness to be reached by its owner binary."""

import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys

from tools.proof_receipt import candidate_sha256, proof_identity, require, write_receipt


OWNER = "//crates/pulsebeam-rtc:rtcp_reporting_proof"
WITNESSES = {
    "unit_tests": (
        "egress::tests::canonical_sender_report_projects_the_committed_offset_across_wrap",
        "egress::tests::rtcp_reporting::sender_report_correspondence_preserves_wire_facts",
        "ingress::tests::negotiated_reduced_size_feedback_does_not_replace_compound_reports",
        "ingress::tests::retirement_fences_queued_delivery_and_reclaims_receiver_without_rid_reassociation",
        "receive_stream::rr_math::report_matches_the_receiver_event_ledger",
        "receive_stream::rr_math::loss_projection_respects_signed_and_scaled_field_limits",
        "receive_stream::rr_math::extended_sequence_projects_to_wire_width_and_checks_internal_bounds",
        "receive_stream::rr_math::sr_delay_rounds_down_in_compact_ntp_units_and_clamps",
        "receive_stream::rr_math::jitter_projection_clamps_instead_of_wrapping",
    ),
    "media_ingress": ("mixed_direction_native_publisher_recovers_loss_as_primary_media",),
}


def main():
    binaries = dict(zip(WITNESSES, map(Path, sys.argv[1:]), strict=True))
    for owner, tests in WITNESSES.items():
        for name in tests:
            run = subprocess.run(
                [str(binaries[owner].absolute()), "--exact", name, "--test-threads=1"],
                text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                timeout=30, check=False,
            )
            print(run.stdout, end="", flush=True)
            require(
                run.returncode == 0
                and re.search(rf"^test {re.escape(name)} \.\.\. ok$", run.stdout, re.M)
                and re.search(r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", run.stdout, re.M),
                f"expected exactly one reached and passing test: {owner} {name}",
            )
    sources = {}
    for name, path in {"driver": Path(__file__), **binaries}.items():
        with path.open("rb") as file:
            sources[name] = hashlib.file_digest(file, "sha256").hexdigest()
    properties = tuple(name for tests in WITNESSES.values() for name in tests)
    identity = proof_identity(
        owner=OWNER,
        engine="rust-libtest-wire-and-native-rtc",
        sources=sources,
        features=("literal-wire", "control:wrong-expected-reporter", "native-peer-srtcp"),
        tools={"test-executor": f"Python {sys.version.split()[0]} over Bazel Rust test binaries"},
        properties=properties,
    )
    write_receipt(
        Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]), identity,
        domain="Bounded RTC owner report and retirement traces plus one native NACK/RTX/RR flow.",
        trust=(
            "Owner wire witnesses start at plaintext RTCP and the local RTP commit/refusal boundary.",
            "Native publisher stats witness NACK and RR consumption, not all RTCP peer profiles.",
            "RTP/NTP correspondence preserves values; it does not establish clock alignment.",
        ),
        cost={"owner_witnesses": len(WITNESSES["unit_tests"]), "native_witnesses": len(WITNESSES["media_ingress"])},
    )
    print(f"{OWNER} candidate_sha256={candidate_sha256(identity)}")


if __name__ == "__main__":
    main()
