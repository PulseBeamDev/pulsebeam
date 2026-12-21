"""Check that both WAN transport and Link reach their protected transmission witnesses."""

import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys

from tools.proof_receipt import proof_identity, require, write_receipt


OWNER = "//crates/pulsebeam-link:wan_transmission_proof"
WITNESSES = {
    "link": (
        "wan::tests::exact_binding_gates_link_delivery_of_full_position",
        "wan::tests::protected_nack_resolves_to_the_writer_and_rtx_reenters_the_primary",
    ),
    "transport": (
        "dtls_srtp::srtp::wan::tests::rollover_and_late_packets_share_one_authenticated_replay_context",
        "dtls_srtp::srtp::wan::tests::only_definite_zero_handoff_retries_the_same_seal",
        "dtls_srtp::srtp::wan::session::tests::srtcp_accounts_for_accepted_loss_not_unsent_holes",
        "dtls_srtp::srtp::wan::session::tests::srtcp_nack_and_rtx_use_the_exact_live_primary_in_both_directions",
        "dtls_srtp::srtp::wan::session::tests::live_deadline_renewal_keeps_binding_without_extending_prepared_packets",
        "dtls_srtp::srtp::wan::tests::queued_media_is_fenced_by_mtu_path_lease_and_binding_retirement",
        "dtls_srtp::srtp::wan::session::tests::authenticated_offer_retries_lost_accept_and_each_direction_proves_its_path",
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
        features=("native-dtls-srtp", "independent-ssrc-index", "socket-handoff-outcome"),
        tools={"rust-libtest": "embedded in Bazel Rust test binaries"}, properties=cases,
    )
    write_receipt(
        Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]), identity,
        domain="Bounded owner traces for authenticated establishment, lease renewal, directional bindings, rollover, NACK, RTX and exact socket outcomes.",
        trust=(
            "Virtual time and local queues distinguish lease/authority from successful operation of an actual host network.",
            "The host owns nonfragmentation, the MTU error oracle and exact reporting of kernel acceptance.",
            "Regional reachability and publication installation are established by their own witnesses.",
        ),
        cost={"witnesses": len(cases)},
    )


if __name__ == "__main__":
    main()
