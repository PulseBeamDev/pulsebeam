"""Select the ICE-TCP owner witnesses without rerunning the full native gate."""

from pathlib import Path
import re
import subprocess
import sys


if __name__ == "__main__":
    owner = Path(sys.argv[1]).absolute()
    witnesses = (
        "ice_tcp::tests::adopted_writer_is_fenced_by_socket_incarnation_at_every_small_split",
        "ice_tcp::tests::first_stun_is_delivered_once_and_ack_fences_following_frames",
        "node::transport_conformance::concurrent_dual_stack_tcp_sdk_payloads",
    )
    result = subprocess.run(
        [owner, "--exact", *witnesses, "--nocapture", "--test-threads=1"],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        timeout=55,
    )
    print(result.stdout, end="", flush=True)
    if result.returncode or not re.search(
        rf"^test result: ok\. {len(witnesses)} passed; 0 failed; 0 ignored;",
        result.stdout,
        re.M,
    ):
        raise SystemExit("expected every ICE-TCP owner witness to pass")
