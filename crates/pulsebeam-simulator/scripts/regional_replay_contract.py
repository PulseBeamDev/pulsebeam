"""Check a directed regional cut/repair and reduce its concrete output failures."""

import argparse
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile


CASE = "tests::native_runtime::provisioned::regional::replay::directed_cut_and_repair"
PROGRAM = "outputs/regional-program.history"
FAILURE = "outputs/regional-failure.json"


def read_json(path):
    return json.loads(path.read_text())


def run(args, root, label, *, program=None, bundle=None):
    output = root / label
    output.mkdir()
    env = os.environ.copy()
    env.pop("PULSEBEAM_SIM_HISTORY", None)
    env.pop("PULSEBEAM_SIM_SEED", None)
    env.update(TEST_UNDECLARED_OUTPUTS_DIR=str(output), RUST_LOG="off")
    command = [sys.executable, str(args.runner), str(args.binary), "--jobs", "1",
               "--incident-cli", str(args.incident_cli)]
    if bundle is not None:
        command.extend(["--replay-bundle", str(bundle)])
    else:
        command.extend(["--exact", "--filter", CASE])
    if program is not None:
        path = output / "program.history"
        path.write_text(json.dumps(program) + "\n")
        env["PULSEBEAM_SIM_HISTORY"] = str(path)
        command.extend(["--seed", str(program["seed"])])
    completed = subprocess.run(command, env=env, check=False)
    manifest_path, = output.glob("simulations/run-*/manifest.json")
    manifest = read_json(manifest_path)
    case, = manifest["cases"]
    assert case["case"] == CASE and "evidence_error" not in case, case
    assert (completed.returncode, manifest["status"], case["failure"]) in (
        (0, "passed", None), (1, "failed", "exit"),
    ), manifest
    return manifest_path.parent / case["directory"], case


def failure_at(case_dir):
    path = case_dir / FAILURE
    return read_json(path) if path.is_file() else None


def reduce_failure(args, root, original):
    failure = failure_at(original)
    assert failure is not None, f"no reached regional output failure in {original}"
    program = read_json(original / PROGRAM)
    # Shorten the virtual observation window, but do not remove the cut, its
    # probe, or the repair. Each candidate is a separately isolated execution.
    if program["observe_cut_ms"] <= 100:
        return original
    shorter = program | {"observe_cut_ms": 100}
    candidate, _ = run(args, root, "shorter", program=shorter)
    if failure_at(candidate) == failure:
        assert read_json(candidate / PROGRAM) == shorter
        return candidate
    return original


def check_contract(args, root):
    _, case = run(args, root, "nominal")
    assert case["status"] == "passed", case

    # Change the assertion, not what the live source sends or the receiver sees.
    program = read_json(args.authored) | {"expected_repaired": "wrong-output"}
    original, case = run(args, root, "original", program=program)
    assert case["status"] == "failed", case
    assert read_json(original / PROGRAM) == program
    failure = failure_at(original)
    assert failure is not None and failure["phase"] == "repaired", failure
    assert failure["reached_cut"] == program["cut"]
    assert failure["source_generation"] > 0
    active = failure["active_source"]
    assert (active["participant"], active["track"]) == ("alice", "feed") and active["publication"]
    output = failure["offending_output"]
    assert output["source"] == active and output["sequence"] > 0
    assert bytes(output["payload"]) == b"after-repair"

    reduced = reduce_failure(args, root, original)
    assert reduced != original, "the shorter program did not reproduce the same failure"
    replayed, case = run(args, root, "replayed", bundle=reduced)
    assert case["status"] == "failed", case
    assert read_json(replayed / PROGRAM) == read_json(reduced / PROGRAM)
    assert failure_at(replayed) == failure


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("runner", type=Path)
    parser.add_argument("binary", type=Path)
    parser.add_argument("authored", type=Path)
    parser.add_argument("--incident-cli", type=Path, required=True)
    parser.add_argument("--reduce-bundle", type=Path, help="reduce a failed regional case directory")
    args = parser.parse_args()
    output = os.environ.get("TEST_UNDECLARED_OUTPUTS_DIR")
    root = Path(tempfile.mkdtemp(prefix="regional-replay-", dir=output)).resolve()
    if args.reduce_bundle is None:
        check_contract(args, root)
        return
    bundle = (Path(os.environ.get("BUILD_WORKING_DIRECTORY", ".")) / args.reduce_bundle).resolve()
    original, _ = run(args, root, "original", bundle=bundle)
    assert failure_at(original) == failure_at(bundle), "original failure did not replay"
    result = reduce_failure(args, root, original)
    print("Replay: " + shlex.join(["./bazel", "run", "//:replay", "--", "--replay-bundle", str(result)]),
          flush=True)


if __name__ == "__main__":
    main()
