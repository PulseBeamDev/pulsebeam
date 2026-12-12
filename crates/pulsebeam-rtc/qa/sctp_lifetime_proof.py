"""Run SCTP ownership correspondence and exact ordinary native witnesses."""

import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys

from tools.proof_receipt import candidate_sha256, proof_identity, require, write_receipt


OWNER = "//crates/pulsebeam-rtc:sctp_lifetime_proof"
MODEL = "sctp::ownership_proof::bounded_owner_relation_rejects_semantic_controls"
WITNESSES = tuple(f"sctp::tests::{name}" for name in (
    "data_channel_admission_uses_actual_association_stream_capacity",
    "data_channel_open_events_expose_assigned_identity_and_complete_configuration",
    "dcep_open_enforces_dtls_role_for_explicit_ids",
    "managed_installation_owns_funded_waiting_cancellation_and_reset_progress",
    "bounded_fragment_reassembly_fences_only_the_installed_stream",
    "data_channel_reuse_waits_for_both_resets_and_discards_old_lifetime_events",
    "data_channel_negotiated_stream_preserves_empty_message_boundaries",
))
DOMAINS = {
    "stream_admission": 2 * 5 * 65_536 * 4,
    "directional_limits": 11**3 * (4 + 2),
    "reset_and_native_drain": 64,
    "notifications_and_event_credit": 3 * 3 * 2 * 2 + 6 * 6 * 3,
}
CONTROLS = (
    "ignore_local_dcep_parity",
    "skip_peer_capacity_recheck",
    "use_local_bound_for_outbound",
    "accept_one_sided_reset",
    "skip_native_receive_drain",
    "ignore_notification_generation",
    "forget_unconsumed_event_credit",
)


def exact(binary, name):
    run = subprocess.run(
        [str(binary.absolute()), "--exact", name, "--nocapture", "--test-threads=1"],
        capture_output=True, text=True, timeout=30, check=False,
    )
    print(run.stdout, run.stderr, sep="", end="", flush=True)
    require(run.returncode == 0 and re.search(
        r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", run.stdout, re.M
    ), f"expected exactly one passing owner test: {name}")
    return run.stdout


def measurements(log, prefix, expected):
    pairs = re.findall(rf"^{prefix} ([a-z_]+) ([1-9][0-9]*)$", log, re.M)
    values = {name: int(value) for name, value in pairs}
    require(len(pairs) == len(values) and values.keys() == set(expected), f"wrong {prefix} evidence")
    return values


def main(binary, sources):
    transcript = exact(binary, MODEL)
    cases = measurements(transcript, "sctp-owner-cases", DOMAINS)
    require(cases == DOMAINS, "incomplete bounded owner relation")
    controls = measurements(transcript, "sctp-owner-control", CONTROLS)
    for name in WITNESSES:
        exact(binary, name)
    digests = {}
    for path in (binary, *sources):
        with path.open("rb") as stream:
            digests[str(path)] = hashlib.file_digest(stream, "sha256").hexdigest()
    identity = proof_identity(
        owner=OWNER, engine="finite-enumeration+rust-owner-witnesses", sources=digests,
        features=("typed-sctp-owner-v1", "ordinary-dcsctp-pair", *(f"control:{name}" for name in CONTROLS)),
        tools={"test-executor": f"Python {sys.version.split()[0]} over Bazel Rust libtest"},
        properties=(MODEL, *DOMAINS, *WITNESSES),
    )
    write_receipt(
        Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]), identity,
        domain="All u16 SIDs for two DTLS roles and five capacity representatives; boundary grid for "
               "directional sizes and DCEP configuration; Boolean reset/drain facts; current, absent "
               "and stale generations and bounded/overflow queue credits; six concrete owner traces.",
        trust=("Predicates are compiled from the shipping SCTP owner; reference relations and seeded "
               "controls are bounded, not a refinement proof for arbitrary histories.",
               "Native dcSCTP supplies association metrics, reset callbacks and FIFO progress in the "
               "ordinary paired witnesses. No native implementation proof or hostile wire input.",
               "Credits cover the tracked local queue, config, reset and payload records, not allocator "
               "overhead, native reassembly or outputs the caller already consumed."),
        cost={**cases, **{f"control_{name}_mismatches": count for name, count in controls.items()},
              "semantic_controls": len(controls), "native_witnesses": len(WITNESSES)},
    )
    print(f"{OWNER} candidate_sha256={candidate_sha256(identity)}")


if __name__ == "__main__":
    binary_path, *source_paths = map(Path, sys.argv[1:])
    main(binary_path, source_paths)
