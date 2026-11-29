"""Qualify seeded Bolero execution and bounded libFuzzer coverage of the transport leaf."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess


RUNS = 256
SEED = 173
WIDTH = 7
SEQUENCE_ASSERTION = "RTP sequence octets match network order"


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def run(executable, phase, root, receipts, source, *, fuzzer_args=None, novel=None, reverse_order=False):
    witness = receipts / f"{phase}.decoded"
    env = {"HOME": str(root), "LANG": "C", "PB_FUZZ_INPUT": str(source), "PB_FUZZ_WITNESS": str(witness)}
    if fuzzer_args is not None:
        env["BOLERO_LIBFUZZER_ARGS"] = fuzzer_args
    if novel is not None:
        env["PB_FUZZ_NOVEL"] = str(novel)
    if reverse_order:
        env["PB_FUZZ_REVERSE_ORDER"] = "1"
    result = subprocess.run([executable], cwd=root, env=env, capture_output=True, text=True, timeout=30)
    log = result.stdout + result.stderr
    (receipts / f"{phase}.log").write_text(log)
    print(f"{phase}: exit {result.returncode}\n{log}", end="")
    if reverse_order:
        require(result.returncode != 0 and SEQUENCE_ASSERTION in log and not witness.exists(),
                f"{phase}: reversed expectation must fail at the sequence assertion")
        return log
    require(result.returncode == 0, f"{phase}: driver failed")
    require(witness.is_file() and witness.read_bytes() == source.read_bytes(),
            f"{phase}: missing or incorrect decoded witness for the exact input")
    return log


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("native", "libfuzzer", "input", "leaf", "predicate"):
        parser.add_argument(f"--{name}", type=lambda val: Path(val).absolute(), required=True)
    args = parser.parse_args()
    root = Path(os.environ["TEST_TMPDIR"]).absolute()
    receipts = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]).absolute()
    require(args.input.is_file(), "mandatory RTP header corpus input is missing")
    seed = args.input.read_bytes()
    require(len(seed) == WIDTH and seed[0] != seed[1],
            "mandatory RTP seed must contain seven bytes and distinguish byte order")
    (root / "qualification-root").touch()
    corpus = root / "corpus"
    corpus.mkdir()
    shutil.copyfile(args.input, corpus / "rtp-header-fields")
    run(args.native, "native", root, receipts, args.input)
    run(args.native, "native-reversed", root, receipts, args.input, reverse_order=True)
    control = run(args.libfuzzer, "libfuzzer-reversed", root, receipts, args.input,
                  fuzzer_args="-runs=1 corpus/rtp-header-fields", reverse_order=True)
    require("Running: corpus/rtp-header-fields" in control,
            "libFuzzer did not start the byte-order control on the mandatory seed")

    novel = receipts / "generated-input"
    flags = f"-seed={SEED} -runs={RUNS} -max_len={WIDTH} corpus"
    log = run(args.libfuzzer, "campaign", root, receipts, args.input, fuzzer_args=flags, novel=novel)
    counters = re.search(r"^INFO: Loaded \d+ modules?\s+\((\d+) inline 8-bit counters\)", log, re.M)
    done = re.search(r"^#(\d+)\s+DONE\s+cov:\s*(\d+)", log, re.M)
    # The Rust leaf alone is instrumented, so engine or harness coverage cannot satisfy this.
    require(counters and int(counters[1]) > 0 and done and int(done[1]) == RUNS and int(done[2]) > 0,
            "libFuzzer did not finish the bounded campaign with reached leaf counters")
    require(novel.is_file(), "the campaign did not reach the leaf on a generated input")
    generated = novel.read_bytes()
    require(len(generated) == WIDTH and generated != seed, "the generated input is not a distinct concrete case")

    replay = root / "replay-input"
    shutil.copyfile(novel, replay)
    replay_log = run(args.libfuzzer, "replay", root, receipts, replay, fuzzer_args="-runs=1 replay-input")
    require("Running: replay-input" in replay_log and "Executed replay-input" in replay_log,
            "libFuzzer did not execute the generated input in file mode")
    (receipts / "inputs.json").write_text(json.dumps({
        "leaf": args.leaf.name,
        "leaf_sha256": hashlib.sha256(args.leaf.read_bytes()).hexdigest(),
        "predicate_sha256": hashlib.sha256(args.predicate.read_bytes()).hexdigest(),
        "seed_input": seed.hex(), "generated_input": generated.hex(),
        "campaign_flags": flags, "loaded_counters": int(counters[1]), "reached_edges": int(done[2]),
    }, indent=2) + "\n")


if __name__ == "__main__":
    main()
