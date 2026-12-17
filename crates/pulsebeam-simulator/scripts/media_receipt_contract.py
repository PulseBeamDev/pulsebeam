"""Exercise receipt capture from two existing simulator cases, one child each."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys


CASES = (
    ("every_quality_layer_has_explicit_decoded_reference_facts_test",
     "source_frames_decoded", "decoded", "none", 20),
    ("decoded_structurally_complete_corrupt_h264_must_not_count_as_rendered_test",
     "source_frames_received", "encoded", "corrupt_h264_payload", 1),
)


def check_case(runner, runtime, output, name, predicate, grade, fault, sample_min_frames):
    output.mkdir()
    case = f"tests::video::{name}"
    subprocess.run([sys.executable, runner, *runtime, "--exact", "--filter", case, "--jobs", "1"],
                   env=os.environ | {"TEST_UNDECLARED_OUTPUTS_DIR": str(output)}, check=True)
    manifest_path, = output.glob("simulations/run-*/manifest.json")
    manifest = json.loads(manifest_path.read_text())
    assert manifest["status"] == "passed"
    assert manifest["replay_target"] == "//:replay"
    assert set(manifest["proof"]["inputs"]) == {"runner", "python", "simulator", "incident_cli"}, manifest["proof"]
    result, = manifest["cases"]
    assert result["case"] == case and result["status"] == "passed"
    receipt = result["media_receipt"]
    assert receipt["version"] == 1 and receipt["runtime_sha256"] == manifest["proof"]["sha256"]
    claim, = receipt["claims"]
    assert claim == {
        "predicate": predicate, "grade": grade, "fault": fault, "sample_min_frames": sample_min_frames,
        "direction": "publish_to_subscribe", "path": "single_node",
        "source_endpoint": "native_rtc", "receiver_endpoint": "native_rtc",
        "source_slot": 1, "receiver_slot": 2,
        "source_generation": claim["source_generation"], "receiver_generation": claim["receiver_generation"],
    }, claim
    assert all(type(claim[key]) is int and claim[key] > 0 for key in ("source_generation", "receiver_generation"))
    directory = manifest_path.parent / result["directory"]
    assert json.loads((directory / "result.json").read_text()) == result
    assert not (directory / "trace.log").exists() and not (directory / "outputs").exists()
    return receipt["runtime_sha256"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("runner", type=Path)
    parser.add_argument("runtime", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    output = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    proofs = {check_case(args.runner, args.runtime, output / case[2], *case) for case in CASES}
    assert len(proofs) == 1, "the two grades did not come from the same tested runtime"


if __name__ == "__main__":
    main()
