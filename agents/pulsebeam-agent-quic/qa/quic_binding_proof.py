"""Select and require each native QUIC witness from its production owner."""

from pathlib import Path
import re
import subprocess
import sys


if __name__ == "__main__":
    for owner, witness in zip(sys.argv[1::2], sys.argv[2::2], strict=True):
        print(f"Native QUIC witness: {witness}", flush=True)
        result = subprocess.run(
            [Path(owner).absolute(), "--exact", witness, "--nocapture", "--test-threads=1"],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=60,
        )
        print(result.stdout, end="", flush=True)
        if result.returncode or not re.search(
            r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", result.stdout, re.M
        ):
            raise SystemExit(f"{witness}: expected exactly one passing owner witness")
