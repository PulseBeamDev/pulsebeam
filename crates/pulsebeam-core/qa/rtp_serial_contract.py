"""Prove the production RTP coordinate extensions over their full input domains."""

import argparse
import json
import os
from pathlib import Path
import shutil

from host_contract import (
    Binding, RUSTC, TRIPLE, add_tool_arguments, check_report, internal_infeasible,
    named_checks, record, require, sha256, stage_toolchain,
)
from proof_receipt import proof_identity, write_receipt
from proof_resources import measure


HARNESSES = ("exact_u16", "exact_u32")
ASSERTION = "nearest congruent RTP coordinate"
COVERS = ("extension accepted", "half-cycle ambiguous", "before origin", "position overflow")
DOMAIN = "all raw u16 and u32 coordinates, independently paired with all u64 anchors"
FLAGS = ("--exact", "-Z", "unstable-options")


def check_obligations(report, result, binding, harness, *, wrong_half):
    checks, cost = check_report(report, binding, harness,
                                failure_type="assertion_failure" if wrong_half else None)

    def obligation(category, description, status):
        found = named_checks(checks, binding.source, harness, category, description)
        require(len(found) == 1 and found[0]["status"] == status,
                f"{harness}: expected one {status} {category}: {description}")
        return found[0]

    equality = obligation("assertion", json.dumps(ASSERTION), "Failure" if wrong_half else "Success")
    for cover in COVERS:
        obligation("cover", cover, "Satisfied")
    require(any(check["function"] == "rtp_serial::extend" and check["location"]["file"] == str(binding.leaf)
                for check in checks), f"{harness}: missing checks in the shipped arithmetic leaf")
    require(result.returncode == int(wrong_half), f"{harness}: unexpected Kani exit status")
    for check in checks:
        status, category = check["status"], check["category"]
        resolved = status == ("Satisfied" if category == "cover" else "Success")
        resolved |= status == "Unreachable" and internal_infeasible(check, binding)
        require(resolved or (wrong_half and check == equality),
                f"{harness}: unresolved or unexpected Kani obligation: {check}")
    return cost


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    add_tool_arguments(parser, "harness", "leaf")
    args = parser.parse_args()
    root = Path(os.environ["TEST_TMPDIR"]).absolute()
    receipts = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]).absolute()
    bin_dir, env = stage_toolchain(args, root, receipts)
    sources = (args.harness, args.leaf)
    digests = tuple(map(sha256, sources))
    cost = {}

    for harness in HARNESSES:
        for suffix in ("exact", "wrong-half"):
            wrong_half = suffix == "wrong-half"
            name = f"{harness}-{suffix}"
            cwd = root / name
            cwd.mkdir()
            source, leaf = (cwd / path.name for path in sources)
            for original, staged in zip(sources, (source, leaf), strict=True):
                shutil.copyfile(original, staged)
            binding = Binding(source, leaf, *digests)
            require(binding.matches(), f"{name}: staged proof input changed")
            report = receipts / f"{name}.json"
            require(not report.exists(), f"{name}: refusing to reuse a report")
            proof_env = env | ({"RUSTFLAGS": f"{env['RUSTFLAGS']} --cfg rtp_wrong_half"} if wrong_half else {})
            result = measure([bin_dir / "kani", source, "--harness", harness, *FLAGS, "--export-json", report],
                             name, cwd=cwd, env=proof_env)
            record(receipts, name, result)
            require(report.is_file(), f"{name}: Kani did not export a verification report")
            measured = check_obligations(json.loads(report.read_text()), result, binding, harness, wrong_half=wrong_half)
            if not wrong_half:
                cost.update({f"{harness}_{metric}": value for metric, value in measured.items()})

    paths = ("crates/pulsebeam-core/qa/rtp_serial_proof.rs", "crates/pulsebeam-core/src/rtp_serial.rs")
    identity = proof_identity(
        owner="//crates/pulsebeam-core:rtp_serial_proof", engine="kani",
        sources=dict(zip(paths, digests, strict=True)),
        features=(*FLAGS, TRIPLE, env["RUSTFLAGS"], *HARNESSES),
        tools={"kani": "0.68.0", "cbmc": "6.11.0", "rustc": RUSTC, "solver": "cadical"},
        properties=tuple(f"{harness}: {property_name}" for harness in HARNESSES for property_name in (ASSERTION, *COVERS)),
    )
    write_receipt(receipts, identity, domain=DOMAIN,
                  trust=("Kani compiler and CBMC machine model", "pure coordinate arithmetic only"), cost=cost)


if __name__ == "__main__":
    main()
