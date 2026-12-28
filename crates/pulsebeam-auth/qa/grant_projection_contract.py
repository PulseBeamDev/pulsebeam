"""Check the shipped principal-to-grants projection with symbolic authority inputs."""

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


HARNESS = "preserves_grant_scope"
ASSERTIONS = (
    "projection acceptance",
    "projection preserves credential and binding",
    "scope does not widen",
    "scoped grants are not discarded",
)
COVERS = (
    "default without join",
    "existing identity denied",
    "renewal removes join",
    "no default room",
    "default room operation allowed",
    "authorized non-default room",
    "expiry boundary decisive",
)
FLAGS = ("--exact", "-Z", "unstable-options")


def string_comparison_precondition(check):
    # CBMC models the equality of the adapter's strings with its builtin memcmp.
    # Require both buffer-readability preconditions to succeed like other checks.
    return (check["category"] == "precondition" and check["function"] == "memcmp"
            and check["location"]["file"] == "<builtin-library-memcmp>"
            and check["description"] in {"memcmp region 1 readable", "memcpy region 2 readable"})


def check_obligations(report, result, binding, *, widened):
    checks, cost = check_report(report, binding, HARNESS,
                                failure_type="assertion_failure" if widened else None,
                                proven_guard=string_comparison_precondition)
    failures = []
    for assertion in ASSERTIONS:
        expected = "Failure" if widened and assertion == "scope does not widen" else "Success"
        found = named_checks(checks, binding.source, HARNESS, "assertion", json.dumps(assertion))
        require(len(found) == 1 and found[0]["status"] == expected,
                f"expected {expected} assertion: {assertion}")
        if expected == "Failure":
            failures.extend(found)
    for cover in COVERS:
        found = named_checks(checks, binding.source, HARNESS, "cover", cover)
        require(len(found) == 1 and found[0]["status"] == "Satisfied", f"missing cover: {cover}")
    require(any(check["location"]["file"] == str(binding.leaf) for check in checks),
            "missing checks from the shipped projection")
    require(result.returncode == int(widened), "unexpected Kani exit status")
    for check in checks:
        expected = "Satisfied" if check["category"] == "cover" else "Success"
        require(check["status"] == expected or check in failures,
                f"unresolved or unexpected Kani obligation: {check}")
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
    for name, widened in (("scoped", False), ("widened-expiry", True)):
        cwd = root / name
        cwd.mkdir()
        source, leaf = (cwd / path.name for path in sources)
        for original, staged in zip(sources, (source, leaf), strict=True):
            shutil.copyfile(original, staged)
        binding = Binding(source, leaf, *digests)
        report = receipts / f"{name}.json"
        require(not report.exists(), "refusing to reuse a report")
        proof_env = env | ({"RUSTFLAGS": f"{env['RUSTFLAGS']} --cfg grant_projection_wrong_scope"}
                           if widened else {})
        result = measure([bin_dir / "kani", source, "--harness", HARNESS, *FLAGS, "--export-json", report],
                         name, cwd=cwd, env=proof_env)
        record(receipts, name, result)
        require(report.is_file(), "Kani did not export a verification report")
        measured = check_obligations(json.loads(report.read_text()), result, binding, widened=widened)
        if not widened:
            cost = measured

    paths = ("crates/pulsebeam-auth/qa/grant_projection_proof.rs",
             "crates/pulsebeam-core/src/auth/projection.rs")
    identity = proof_identity(
        owner="//crates/pulsebeam-auth:grant_projection_proof", engine="kani",
        sources=dict(zip(paths, digests, strict=True)),
        features=(*FLAGS, TRIPLE, env["RUSTFLAGS"], HARNESS),
        tools={"kani": "0.68.0", "cbmc": "6.11.0", "rustc": RUSTC, "solver": "cadical"},
        properties=(*ASSERTIONS, *COVERS),
    )
    write_receipt(receipts, identity,
                  domain="fresh, roomless and existing projections with symbolic equality keys, "
                         "actions and filter matches, over all u64 expiries and query times",
                  trust=("Kani compiler and CBMC machine model", "IDs, grant matching and verified "
                         "input are abstracted in Kani; concrete ports are checked by //server/auth:contract"),
                  cost=cost)


if __name__ == "__main__":
    main()
