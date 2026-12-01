"""Check fixed counter/bitmap boundary vectors and reject an early cutoff."""

import argparse
import json
import os
from pathlib import Path
import shutil

from host_contract import (
    Binding, RUSTC, TRIPLE, add_tool_arguments, allocated_pointer_guard, check_report,
    named_checks, record, require, sha256, stage_toolchain,
)
from proof_receipt import proof_identity, write_receipt
from proof_resources import measure

HARNESS = "replay_boundary_vectors"
ASSERTION = "boundary vector matches decision and exact next state"
COVERS = (
    "distance 63 empty bit exercised",
    "distance 63 set bit exercised",
    "distance 64 exercised",
    "advance by 63 exercised",
    "advance by 64 exercised",
)
LEAF_FUNCTION = "replay_window::ReplayWindow::accept"


def check_vectors(report, result, binding, *, mutant):
    checks, cost = check_report(report, binding, HARNESS,
                                failure_type="assertion_failure" if mutant else None,
                                proven_guard=allocated_pointer_guard)
    assertion = named_checks(checks, binding.source, HARNESS, "assertion", json.dumps(ASSERTION))
    require(len(assertion) == 1 and assertion[0]["status"] == ("Failure" if mutant else "Success"),
            "expected the exact state assertion to distinguish distance 63 from 64")
    for name in COVERS:
        cover = named_checks(checks, binding.source, HARNESS, "cover", name)
        require(len(cover) == 1 and cover[0]["status"] == "Satisfied", f"missing boundary cover: {name}")
    # The ordered branches make both checked_sub failure paths infeasible.
    guards = named_checks(checks, binding.leaf, LEAF_FUNCTION, "assertion",
                          json.dumps("replay index ordering changed"))
    require(len(guards) == 2 and all(check["status"] == "Unreachable" for check in guards),
            "both subtraction failure paths in the actual transition must be unreachable")
    require(result.returncode == int(mutant) and all(
        (check["status"] == "Satisfied" if check["category"] == "cover" else check["status"] == "Success")
        or check in guards or (mutant and check == assertion[0]) for check in checks
    ), "unexpected Kani exit status or unresolved obligation")
    return cost


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    add_tool_arguments(parser, "harness", "leaf")
    args = parser.parse_args()
    root = Path(os.environ["TEST_TMPDIR"]).absolute()
    receipts = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]).absolute()
    bin_dir, env = stage_toolchain(args, root, receipts)
    harness_digest, leaf_digest = sha256(args.harness), sha256(args.leaf)
    flags = ["--harness", HARNESS, "--exact", "-Z", "unstable-options", "--unwind", "2"]
    for name, mutant in (("boundary-vectors", False), ("early-cutoff", True)):
        cwd = root / name
        cwd.mkdir()
        source, leaf = cwd / args.harness.name, cwd / args.leaf.name
        shutil.copyfile(args.harness, source)
        if mutant:
            text = args.leaf.read_text()
            require(text.count("if delta >= 64 ||") == 1, "missing unique cutoff to calibrate")
            leaf.write_text(text.replace("if delta >= 64 ||", "if delta >= 63 ||"))
        else:
            shutil.copyfile(args.leaf, leaf)
        binding = Binding(source, leaf, harness_digest, sha256(leaf) if mutant else leaf_digest)
        require(binding.matches(), f"{name}: could not bind staged sources")
        output = receipts / f"{name}.json"
        require(not output.exists(), f"{name}: refusing to reuse a report")
        result = measure(
            [bin_dir / "kani", source, *flags, "--export-json", output],
            role=name, cwd=cwd, env=env,
        )
        record(receipts, name, result)
        require(output.is_file(), f"{name}: Kani did not export a verification report")
        observed = check_vectors(json.loads(output.read_text()), result, binding, mutant=mutant)
        if not mutant:
            cost = observed

    identity = proof_identity(
        owner="//crates/pulsebeam-transport:replay_window_boundary_proof", engine="kani",
        sources={
            "crates/pulsebeam-transport/qa/replay_window_vectors.rs": harness_digest,
            "crates/pulsebeam-transport/src/dtls_srtp/srtp/replay_window.rs": leaf_digest,
        },
        features=(*flags, TRIPLE, env["RUSTFLAGS"]),
        tools={"kani": "0.68.0", "cbmc": "6.11.0", "rustc": RUSTC, "solver": "cadical"},
        properties=(ASSERTION, *COVERS),
    )
    write_receipt(receipts, identity, domain="12 fixed u64 counter and bitmap vectors",
                  trust=("pinned Kani compiler and CBMC machine model",), cost=cost)


if __name__ == "__main__":
    main()
