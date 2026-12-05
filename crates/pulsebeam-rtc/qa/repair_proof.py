"""Run the exact ordinary media-repair witnesses in their existing owners."""

import hashlib
import os
from pathlib import Path
import platform
import re
import subprocess
import sys
from time import monotonic_ns

from proof_receipt import proof_identity, write_receipt


OWNER = "//crates/pulsebeam-rtc:repair_proof"
SIMULATOR = "//crates/pulsebeam-simulator:test_binary"
SIM_SEED = "1"
WITNESSES = {
    "//crates/pulsebeam-rtc:unit_tests": (
        "rtcp::tests::repair_rtcp_keeps_receiver_retries_independent_across_wrap",
        "egress::tests::early_repeat_nack_waits_for_its_rtt_without_blocking_ready_repairs",
        "egress::tests::retained_repairs_fence_rollover_and_share_byte_and_cleanup_budgets",
        "egress::tests::terminal_sender_reclaims_charged_work_without_resetting_continuing_state",
    ),
    "//crates/pulsebeam-rtc:integration_tests_tests/sender_cleanup_test": (
        "native_nack_repairs_accepted_loss_but_not_sender_holes",
        "discarding_uncommitted_work_preserves_native_repairs_and_rtx_numbering",
    ),
    "//crates/pulsebeam:unit_tests": (
        "participant::downstream::video::slot_switch_tests::stable_receiver_retries_until_a_fresh_usable_keyframe_arrives",
        "participant::downstream::video::slot_switch_tests::withdrawing_a_publication_fences_the_old_encoder_and_rebases_on_the_new_keyframe",
        "fabric_node::core::fabric_tests::fabric_refresh_budget_is_shared_by_live_branches_of_one_source",
    ),
    "//crates/pulsebeam-rtc/simulation:interop": (
        "sdpless::sctp_bootstrap_reconciles_dynamic_media_and_repair_without_server_sdp",
    ),
    SIMULATOR: (
        "tests::video::stable_receiver_decodes_after_the_first_pli_response_is_lost_test",
        "tests::video::a_pli_starts_late_subscription_without_natural_keyframe_repeats_test",
    ),
}


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def run_witness(binary, case, *, env, log):
    start = monotonic_ns()
    result = subprocess.run(
        [binary, "--exact", case, "--test-threads=1"],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        env=env,
        timeout=60,
        check=False,
    )
    elapsed_ms = (monotonic_ns() - start) // 1_000_000
    print(result.stdout, flush=True)
    log.write(result.stdout)
    if result.returncode or not re.search(
        rf"^test {re.escape(case)} \.\.\. ok$", result.stdout, re.M
    ) or not re.search(
        r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", result.stdout, re.M
    ):
        raise SystemExit(f"expected exactly one reached and passing Rust witness: {case}")
    print(f"witness elapsed: {elapsed_ms} ms", flush=True)
    log.write(f"witness elapsed: {elapsed_ms} ms\n")
    return elapsed_ms


def main():
    binaries = dict(zip(WITNESSES, map(Path, sys.argv[1:]), strict=True))
    output = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    elapsed_ms = 0
    with (output / "owner_witnesses.log").open("x", encoding="utf-8") as log:
        for owner, cases in WITNESSES.items():
            env = {**os.environ, "PULSEBEAM_SIM_SEED": SIM_SEED} if owner == SIMULATOR else None
            for case in cases:
                trace = f"{owner} {case}"
                print(trace, flush=True)
                log.write(trace + "\n")
                elapsed_ms += run_witness(binaries[owner].resolve(), case, env=env, log=log)

    properties = tuple(case for cases in WITNESSES.values() for case in cases)
    identity = proof_identity(
        owner=OWNER,
        engine="rust-libtest-local-rtc-repair-and-libwebrtc-decode",
        sources={
            Path(__file__).name: sha256(Path(__file__)),
            **{label: sha256(binary) for label, binary in binaries.items()},
        },
        features=("exact-owner-witnesses", "controlled-libwebrtc", f"simulator-seed:{SIM_SEED}"),
        tools={"python": platform.python_version(), "rust-libtest": "embedded in owner binaries"},
        properties=properties,
    )
    write_receipt(
        output,
        identity,
        domain=("Finite local media loss, retry, and retirement cases: primary wrap, matched RTX, "
                "recovery and source changes, and explicit refresh without periodic keyframes."),
        trust=(
            "Receiver-stream and sender-cache witnesses operate on local state; RTC interop and "
            "SFU simulator witnesses use controlled time and libwebrtc peers.",
            "Policy replay is one fixed simulator seed. The witnesses are not one composed "
            "source-change/remote-handoff trace and do not qualify WAN, sockets, or browsers.",
        ),
        cost={"witnesses": len(properties), "child_elapsed_ms": elapsed_ms},
    )
    print(f"{OWNER} receipt {sha256(output / 'proof_receipt.json')}")


if __name__ == "__main__":
    main()
