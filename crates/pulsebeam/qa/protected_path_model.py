"""Run only the regional protection model in the existing Rust owner."""

from pathlib import Path
import re
import subprocess
import sys


if __name__ == "__main__":
    owner = Path(sys.argv[1]).absolute()
    prefix = "control::controller::regional_routing::media_protection::model"
    for case in ("finite_receiver_transitions", "lifecycle_witnesses"):
        name = f"{prefix}::{case}"
        result = subprocess.run(
            [owner, "--exact", name, "--nocapture", "--test-threads=1"],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=20,
        )
        print(result.stdout, end="", flush=True)
        if result.returncode or not re.search(r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", result.stdout, re.M):
            raise SystemExit(f"{name}: expected exactly one passing owner check")
