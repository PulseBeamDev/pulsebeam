"""Check seeded generation and replay one committed program in independent processes."""

import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys


PROPERTY_CASES = (
    "the_seed_selects_the_generated_scenarios",
    "the_generated_space_is_small_enough_to_sample_and_large_enough_to_differ",
)
HISTORY_CASE = "tests::histories::required_intent_histories"
RECEIPT = re.compile(
    r'^\[history-replay\] seed=(\d+) claim=(\S+) input_sha256=([a-f0-9]{64}) applied=(\d+) reached=(.+)$'
)


def run(binary, case, env):
    result = subprocess.run(
        [binary, "--exact", case, "--nocapture", "--test-threads=1"],
        env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=45,
    )
    if result.returncode or "running 1 test\n" not in result.stdout:
        raise AssertionError(f"{case}: did not run one successful case\n{result.stdout}")
    return result.stdout


def refresh_digests(corpus):
    locked = json.loads(corpus.read_text())
    if locked["version"] != 2:
        raise ValueError("unsupported locked input envelope")
    for rows in locked["property_families"].values():
        for row in rows:
            payload = json.dumps(row["scenario"], sort_keys=True, separators=(",", ":")).encode()
            row["sha256"] = hashlib.sha256(payload).hexdigest()
    for row in locked["required_histories"]:
        row["sha256"] = hashlib.sha256(row["history"].encode()).hexdigest()
    corpus.write_text(json.dumps(locked, indent=2, sort_keys=True) + "\n")


def main():
    if sys.argv[1] == "--refresh-digests":
        refresh_digests(Path(sys.argv[2]))
        return
    binary, corpus = map(Path, sys.argv[1:])
    locked = json.loads(corpus.read_text())
    outputs = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    env = os.environ | {"RUST_LOG": "off"}
    for setting in ("PULSEBEAM_SIM_HISTORY", "PULSEBEAM_HISTORY_SEARCH", "PULSEBEAM_SIM_PROPERTY_INCIDENT"):
        env.pop(setting, None)
    for case in PROPERTY_CASES:
        run(binary, f"tests::properties::{case}", env)

    entry, = [row for row in locked["required_histories"] if row["lane"] == "forced-0"]
    history = entry["history"].encode()
    assert hashlib.sha256(history).hexdigest() == entry["sha256"]
    fixture = outputs / "committed.history"
    fixture.write_bytes(history)
    expected = (str(locked["sim_seed"]), "replacement", entry["sha256"],
                str(entry["applied"]), sorted(entry["reached"]))
    receipts = []
    for index in range(2):
        child = outputs / f"run-{index}"
        child.mkdir()
        output = run(binary, HISTORY_CASE, env | {
            "TEST_UNDECLARED_OUTPUTS_DIR": str(child),
            "PULSEBEAM_SIM_HISTORY": str(fixture),
            "PULSEBEAM_SIM_SEED": expected[0],
        })
        assert "[simulation-generated]" not in output, output
        match, = (match for line in output.splitlines() if (match := RECEIPT.fullmatch(line)))
        receipt = (*match.groups()[:4], json.loads(match[5]))
        assert receipt == expected, receipt
        (child / "receipt.json").write_text(json.dumps(receipt) + "\n")
        receipts.append(receipt)
    assert receipts[0] == receipts[1]


if __name__ == "__main__":
    main()
