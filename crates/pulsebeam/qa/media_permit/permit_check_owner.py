"""Run one exact branch witness in the PulseBeam unit owner."""

from pathlib import Path
import re
import subprocess
import sys


if __name__ == "__main__":
    owner = Path(sys.argv[1]).absolute()
    witness = sys.argv[2]
    result = subprocess.run(
        [owner, "--exact", witness, "--nocapture", "--test-threads=1"],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=20,
    )
    print(result.stdout, end="", flush=True)
    if result.returncode or not re.search(
        r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", result.stdout, re.M
    ):
        raise SystemExit(f"{witness}: expected exactly one passing owner witness")
