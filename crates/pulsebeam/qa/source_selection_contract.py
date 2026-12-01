"""Check exact named-source selection on the shipping local decision."""

import argparse
import json
import os
from pathlib import Path
import shutil

from host_contract import (
    Binding, RUSTC, TRIPLE, add_tool_arguments, check_report, named_checks,
    record, require, sha256, stage_toolchain,
)
from proof_receipt import proof_identity, write_receipt
from proof_resources import measure


OWNER = "//crates/pulsebeam:source_selection_kernel_proof"
HARNESS = "exact_named_source"
FLAGS = ("--harness", HARNESS, "--exact", "-Z", "unstable-options")
ASSERTION = "selection returns exactly one eligible publication"
COVERS = (
    "current local owner reached",
    "one owner on several paths reached",
    "distinct eligible publications reached",
    "stale local connection reached",
    "last eligible candidate reached",
)


def obligations(report, binding, negative):
    checks, cost = check_report(report, binding, HARNESS,
                                failure_type="assertion_failure" if negative else None)
    assertion = named_checks(checks, binding.source, HARNESS, "assertion", ASSERTION)
    require(len(assertion) == 1, "missing exact selection obligation")
    for cover in COVERS:
        found = named_checks(checks, binding.source, HARNESS, "cover", cover)
        require(len(found) == 1 and found[0]["status"] == "Satisfied", f"unreached cover: {cover}")
    for check in checks:
        if check == assertion[0] and negative:
            status = "Failure"
        else:
            status = "Satisfied" if check["category"] == "cover" else "Success"
        require(check["status"] == status, f"unexpected selection obligation: {check}")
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
    for label in ("shipping", "first-wins"):
        work = root / label
        work.mkdir()
        harness, leaf = (work / item.name for item in (args.harness, args.leaf))
        shutil.copyfile(args.harness, harness)
        shutil.copyfile(args.leaf, leaf)
        require(sha256(leaf) == leaf_sha, "staged selection differs from shipping source")
        negative = label == "first-wins"
        if negative:
            gate = "eligible.next().is_none().then_some(source)"
            text = leaf.read_text()
            require(text.count(gate) == 1, "could not identify the ambiguity check")
            leaf.write_text(text.replace(gate, "Some(source)"))
        binding = Binding(harness, leaf, harness_sha, sha256(leaf), ((args.adapter, adapter_sha),))
        output = receipts / f"{label}.json"
        require(binding.matches() and not output.exists(), "proof inputs changed or stale report exists")
        result = measure(
            [bin_dir / "kani", harness, *FLAGS, "--export-json", output],
            role=label, cwd=work, env=env,
        )
        record(receipts, label, result)
        require(result.returncode == int(negative) and output.is_file(), "selection proof did not run")
        measured = obligations(json.loads(output.read_text()), binding, negative)
        cost.update({f"{label}_{key}": value for key, value in measured.items()})

    identity = proof_identity(
        owner=OWNER, engine="kani",
        sources={
            "crates/pulsebeam/qa/source_selection_proof.rs": harness_sha,
            "crates/pulsebeam/src/control/lifecycle/source_selection.rs": leaf_sha,
            "crates/pulsebeam/src/control/lifecycle.rs": adapter_sha,
        },
        features=(*FLAGS, TRIPLE, env["RUSTFLAGS"], "unwind=6", "control=first-wins"),
        tools={"kani": "0.68.0", "cbmc": "6.11.0", "rustc": RUSTC, "solver": "cadical"},
        properties=(ASSERTION, *COVERS, "first-wins fails the exact selection assertion"),
    )
    write_receipt(receipts, identity, cost=cost,
                  domain="three distinct named publication entries, arbitrary route counts and visibility",
                  trust=("named topology provides one entry per publication, not per path",
                         "registry connection, materialization and routed visibility are adapter inputs",
                         "selection inspects at most the first two eligible entries"))


if __name__ == "__main__":
    main()
