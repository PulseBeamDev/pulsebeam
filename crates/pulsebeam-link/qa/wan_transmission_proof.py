"""Check the Fabric session, forwarding and protected transport witnesses."""

import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys

from tools.proof_receipt import proof_identity, require, write_receipt


OWNER = "//crates/pulsebeam-link:wan_transmission_proof"
WITNESSES = {
    "fabric": (
        "cluster::fabric::session::tests::fresh_mutual_tls_binds_one_export_and_transfers_ordered_frames",
        "cluster::fabric::session::tests::protected_udp_uses_the_current_tls_epoch_in_both_directions",
        "cluster::fabric::session::tests::discovery_and_receiver_demand_drive_protected_udp_in_either_tls_role",
        "cluster::fabric::session::tests::control_eof_cancels_media_before_the_session_slot_reopens",
        "cluster::fabric::demand::tests::cost_flip_stops_live_parent_before_replacement_and_fences_delayed_media",
        "cluster::fabric::demand::tests::paced_video_rechecks_selection_and_expiry_before_spending_indices",
        "cluster::fabric::demand::tests::video_fanout_prunes_per_child_and_rechecks_selection_before_sealing",
    ),
    "transport": (
        "dtls_srtp::srtp::wan::fabric::tests::primary_and_repair_share_a_key_but_not_a_sequence_or_replay_window",
        "dtls_srtp::srtp::wan::fabric::tests::receiver_partition_pair_install_is_atomic_and_retirement_terminal",
        "dtls_srtp::srtp::wan::fabric::tests::committed_protection_attempts_exhaust_the_whole_direction",
        "dtls_srtp::srtp::wan::fabric::tests::history::repair_consumes_one_exact_nack_and_rechecks_selection_authority_age_and_budget",
        "dtls_srtp::srtp::wan::fabric::tests::reports::delayed_nack_pairs_unchanged_authenticated_highest_and_excludes_old_aliases",
        "dtls_srtp::srtp::wan::fabric::tests::correlation::repeated_highest_lifts_both_wraps_and_rejects_reordered_snapshots",
        "dtls_srtp::srtp::wan::fabric::tests::statistics::startup_loss_and_ongoing_displacement_use_separate_authenticated_limits",
        "dtls_srtp::srtp::wan::fabric::schedule::tests::only_unfilled_primary_transmission_gaps_trigger_one_nack",
    ),
}


def main():
    binaries = dict(zip(WITNESSES, (Path(arg).absolute() for arg in sys.argv[1:]), strict=True))
    for owner, binary in binaries.items():
        cases = WITNESSES[owner]
        run = subprocess.run(
            [binary, "--exact", "--test-threads=1", *cases],
            capture_output=True, text=True, timeout=30, check=False,
        )
        print(run.stdout + run.stderr, end="", flush=True)
        reached = re.findall(r"^test (.+) \.\.\. ok$", run.stdout, re.M)
        require(run.returncode == 0 and sorted(reached) == sorted(cases),
                f"{owner}: expected each WAN transmission witness to pass exactly once")

    sources = {}
    for name, path in {"driver": Path(__file__), **binaries}.items():
        with path.open("rb") as stream:
            sources[name] = hashlib.file_digest(stream, "sha256").hexdigest()
    cases = tuple(case for group in WITNESSES.values() for case in group)
    identity = proof_identity(
        owner=OWNER, engine="rust-libtest-wan-transmission", sources=sources,
        features=("fabric-tls-exporter", "independent-ssrc-index", "committed-attempts"),
        tools={"rust-libtest": "embedded in Bazel Rust test binaries"}, properties=cases,
    )
    write_receipt(
        Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]), identity,
        domain="Bounded owner traces for authenticated establishment, replacement, directional bindings, rollover, NACK, RTX and attempt limits.",
        trust=(
            "Loopback and virtual time do not establish deployment path quality or independent peer interoperability.",
            "The host owns nonfragmentation, the MTU error oracle and exact reporting of kernel acceptance.",
            "Regional reachability and publication installation are established by their own witnesses.",
        ),
        cost={"witnesses": len(cases)},
    )


if __name__ == "__main__":
    main()
