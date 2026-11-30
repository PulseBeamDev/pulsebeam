"""Run exact witnesses from a Rust unit owner and reject missing or ignored cases."""

from pathlib import Path
import re
import subprocess
import sys


if __name__ == "__main__":
    owner = Path(sys.argv[1]).absolute()
    witnesses = sys.argv[2:]
    if not witnesses or len(witnesses) != len(set(witnesses)):
        raise SystemExit("expected distinct witness names")
    result = subprocess.run(
        [owner, "--exact", *witnesses, "--nocapture", "--test-threads=1"],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=20,
    )
    print(result.stdout, end="", flush=True)
    if result.returncode or not re.search(
        rf"^test result: ok\. {len(witnesses)} passed; 0 failed; 0 ignored;", result.stdout, re.M
    ):
        raise SystemExit(f"expected each witness to pass: {', '.join(witnesses)}")
