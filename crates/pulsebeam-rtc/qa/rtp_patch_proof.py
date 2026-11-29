"""Check bounded typed-registry correspondence and the existing commit-boundary witnesses."""

import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys

from tools.proof_receipt import candidate_sha256, proof_identity, require, write_receipt


OWNER = "//crates/pulsebeam-rtc:rtp_patch_proof"
RTC_TESTS = (
    "rtp_config::tests::patch_proof::bounded_scoped_transition_matches_ownership_relation",
    "rtp_config::tests::patch_proof::early_retirement_control_breaks_rejected_patch_projection",
    "rtp_config::tests::compiled_bindings_share_static_validation_but_not_live_admission",
    "rtp_config::tests::configured_ingress_admits_only_exact_primary_repair_mid_payload_and_rid",
    "rtp_config::tests::pause_preserves_egress_but_terminal_omission_requires_a_fresh_identity",
)
PARTICIPANT_TEST = (
    "participant::transport::tests::scoped_rtp_patch_commits_sender_projection_only_after_rtc_admission"
)


def exact(binary, name):
    run = subprocess.run([str(binary.absolute()), "--exact", name], capture_output=True,
                         text=True, timeout=30, check=False)
    print(run.stdout, run.stderr, sep="", end="", flush=True)
    require(run.returncode == 0 and re.search(
        r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", run.stdout, re.M
    ), f"expected exactly one passing owner test: {name}")


def main(rtc, participant, sources):
    for name in RTC_TESTS:
        exact(rtc, name)
    exact(participant, PARTICIPANT_TEST)
    digests = {}
    for path in (rtc, participant, *sources):
        with path.open("rb") as stream:
            digests[str(path)] = hashlib.file_digest(stream, "sha256").hexdigest()
    identity = proof_identity(
        owner=OWNER,
        engine="finite-enumeration",
        sources=digests,
        features=("scoped-inbound-grid-v1", "participant-unit-tests:sim", "control:early-retirement"),
        tools={"test-executor": f"Python {sys.version.split()[0]} over Bazel Rust test binaries"},
        properties=(*RTC_TESTS, PARTICIPANT_TEST),
    )
    write_receipt(
        Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]), identity,
        domain="1536 scoped typed patches, with one proposed inbound VP8/RTX encoding, an optional "
               "sibling retirement, a pinned outbound namespace, and issued primary/repair aliases",
        trust=("native Rust registry is compiled from the owner module tree",
               "bounded equality classes, not arbitrary histories, namespace occupancy or capacity",
               "participant and RTC adapter checks are concrete, not quantified; native interop is separate"),
        cost={"transitions": 1536, "accepted": 36, "semantic_controls": 1, "adapter_cases": 4},
    )
    print(f"{OWNER} candidate_sha256={candidate_sha256(identity)}")


if __name__ == "__main__":
    rtc_path, participant_path, *source_paths = map(Path, sys.argv[1:])
    main(rtc_path, participant_path, source_paths)
