"""Check inductive position-frontier properties on the shipping Rust leaf."""

import argparse
import json
import os
from pathlib import Path

from host_contract import (
    Binding, RUSTC, TRIPLE, add_tool_arguments, check_report, named_checks,
    record, require, sha256, stage_toolchain,
)
from proof_receipt import proof_identity, write_receipt
from proof_resources import measure

PACKAGE = "crates/pulsebeam-core"
OWNER = "//crates/pulsebeam-core:media_identity_window_proof"
HARNESS = "media_identity_window"
FLAGS = ("--harness", HARNESS, "--exact", "-Z", "unstable-options")
ASSERTION = "position frontier matches exact admission and forgets monotonically"
COVERS = (
    "late hole in the recorded window",
    "extended position crosses 16-bit wrap",
    "final extended position",
    "advancing primary resumes idle window",
    "forgotten position stays behind retention floor",
)
MUTANT = "forget-resume-floor"


def check_case(report, binding, control):
    checks, cost = check_report(report, binding, HARNESS,
                                failure_type="assertion_failure" if control else None)
    property_checks = named_checks(checks, binding.source, HARNESS, "assertion", ASSERTION)
    require(len(property_checks) == 1, "missing exact frontier obligation")
    for cover in COVERS:
        found = named_checks(checks, binding.source, HARNESS, "cover", cover)
        require(len(found) == 1 and found[0]["status"] == "Satisfied", f"unreached cover: {cover}")
    for check in checks:
        if control and check == property_checks[0]:
            status = "Failure"
        else:
            status = "Satisfied" if check["category"] == "cover" else "Success"
        require(check["status"] == status, f"unexpected frontier obligation: {check}")
    return cost


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    add_tool_arguments(parser, "harness", "leaf", "adapter")
    args = parser.parse_args()
    root = Path(os.environ["TEST_TMPDIR"]).absolute()
    receipts = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]).absolute()
    bin_dir, env = stage_toolchain(args, root, receipts)
    harness_sha, leaf_sha, adapter_sha = map(sha256, (args.harness, args.leaf, args.adapter))
    cost = {}
    for name in ("shipping", MUTANT):
        work = root / name
        work.mkdir()
        harness = work / args.harness.name
        leaf = work / args.leaf.name
        harness.write_bytes(args.harness.read_bytes())
        source = args.leaf.read_text()
        control = name == MUTANT
        if control:
            anchor = ".max(self.resume_floor)"
            require(source.count(anchor) == 1, "missing unique resume floor anchor")
            source = source.replace(anchor, "")
        leaf.write_text(source)
        binding = Binding(harness, leaf, harness_sha, sha256(leaf) if control else leaf_sha,
                          ((args.adapter, adapter_sha),))
        require(binding.matches(), "staged proof inputs do not match")
        output = receipts / f"{name}.json"
        require(not output.exists(), "unexpected stale proof output")
        result = measure([bin_dir / "kani", harness, *FLAGS, "--export-json", output], name, cwd=work, env=env)
        record(receipts, name, result)
        require(result.returncode == int(control) and output.is_file(), f"{name}: proof did not run as expected")
        checked = check_case(json.loads(output.read_text()), binding, control)
        cost.update({f"{name}_{key}": value for key, value in checked.items()})

    identity = proof_identity(
        owner=OWNER, engine="kani",
        sources={
            f"{PACKAGE}/qa/media_identity_window_proof.rs": harness_sha,
            f"{PACKAGE}/src/fabric/media_source/window.rs": leaf_sha,
            f"{PACKAGE}/src/fabric/media_source.rs": adapter_sha,
        },
        features=(*FLAGS, TRIPLE, env["RUSTFLAGS"], "unwind=2", f"control={MUTANT}"),
        tools={"kani": "0.68.0", "cbmc": "6.11.0", "rustc": RUSTC, "solver": "cadical"},
        properties=(ASSERTION, *COVERS, f"{MUTANT} fails the frontier assertion"),
    )
    write_receipt(receipts, identity, cost=cost,
                  domain="all valid source frontiers, retained spans 1..4096, and u64 positions",
                  trust=("pinned Kani compiler and CBMC machine model",
                         "position normalization, copy payload authority and map commit belong to owner tests"))


if __name__ == "__main__":
    main()
