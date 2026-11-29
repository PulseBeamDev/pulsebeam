"""Reuse the native WAN owner binary without running unrelated transports."""

from pathlib import Path
import re
import subprocess
import sys


if __name__ == "__main__":
    owner = Path(sys.argv[1]).absolute()
    for test in (
        "protected_send_receipts_charge_only_live_windows_on_the_hop",
        "protected_boundary_datagrams_reach_only_exactly_acknowledged_shard_windows",
        "warm_receive_relays_authenticated_media_without_installing_a_shard_route",
    ):
        name = f"link::wan_host::tests::{test}"
        result = subprocess.run(
            [owner, "--exact", name, "--nocapture", "--test-threads=1"],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=20,
        )
        print(result.stdout, end="", flush=True)
        if result.returncode or not re.search(r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", result.stdout, re.M):
            raise SystemExit(f"{name}: expected exactly one passing owner witness")
