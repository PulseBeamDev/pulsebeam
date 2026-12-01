"""Prove the shared flight retirement kernel, including duplicate disposition."""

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

OWNER = "//crates/pulsebeam-feedback:flight_conservation_proof"
HARNESS = "retire_flight_charge"
FLAGS = ("--harness", HARNESS, "--exact", "-Z", "unstable-options")
ASSERTION = "charge is retired exactly once without consuming other flight"
COVERS = ("last funded charge released", "another funded charge preserved", "unfunded disposition requested")
CONTROL = "leave-charge-live"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    add_tool_arguments(parser, "harness", "leaf", "sender", "feedback")
    args = parser.parse_args()
    root = Path(os.environ["TEST_TMPDIR"]).absolute()
    outputs = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]).absolute()
    bin_dir, env = stage_toolchain(args, root, outputs)
    package = "crates/pulsebeam-feedback"
    bound = {
        f"{package}/qa/flight_proof.rs": args.harness,
        f"{package}/src/sender/flight.rs": args.leaf,
        f"{package}/src/sender.rs": args.sender,
        f"{package}/src/sender/feedback.rs": args.feedback,
    }
    digests = {path: sha256(file) for path, file in bound.items()}
    cost = {}
    for case in ("shipping", CONTROL):
        control = case == CONTROL
        work = root / case
        work.mkdir()
        harness = work / args.harness.name
        leaf = work / args.leaf.name
        harness.write_bytes(args.harness.read_bytes())
        source = args.leaf.read_text()
        if control:
            anchor = "    *in_flight = false;\n"
            require(source.count(anchor) == 1, "missing unique flight charge consumption")
            source = source.replace(anchor, "")
        leaf.write_text(source)
        binding = Binding(harness, leaf, digests[f"{package}/qa/flight_proof.rs"],
                          sha256(leaf) if control else digests[f"{package}/src/sender/flight.rs"],
                          tuple((file, digests[path]) for path, file in bound.items() if file in (args.sender, args.feedback)))
        exported = outputs / f"{case}.json"
        require(binding.matches() and not exported.exists(), "stale proof input or output")
        result = measure([bin_dir / "kani", harness, *FLAGS, "--export-json", exported], case, cwd=work, env=env)
        record(outputs, case, result)
        require(result.returncode == int(control) and exported.is_file(), f"{case}: wrong proof result")
        checks, resources = check_report(json.loads(exported.read_text()), binding, HARNESS,
                                         failure_type="assertion_failure" if control else None)
        assertion = named_checks(checks, harness, HARNESS, "assertion", ASSERTION)
        require(len(assertion) == 1, "missing exact flight conservation assertion")
        for cover in COVERS:
            reached = named_checks(checks, harness, HARNESS, "cover", cover)
            require(len(reached) == 1 and reached[0]["status"] == "Satisfied", f"unreached cover: {cover}")
        for check in checks:
            expected = "Satisfied" if check["category"] == "cover" else "Success"
            if control and check == assertion[0]:
                expected = "Failure"
            require(check["status"] == expected, f"{case}: unexpected obligation {check}")
        cost.update({f"{case}_{key}": value for key, value in resources.items()})
    identity = proof_identity(
        owner=OWNER, engine="kani", sources=digests,
        features=(*FLAGS, TRIPLE, env["RUSTFLAGS"], "unwind=2", f"control={CONTROL}"),
        tools={"kani": "0.68.0", "cbmc": "6.11.0", "rustc": RUSTC, "solver": "cadical"},
        properties=(ASSERTION, *COVERS, f"{CONTROL} fails flight conservation"),
    )
    write_receipt(outputs, identity, cost=cost,
                  domain="arbitrary representable funded sums and two successive dispositions of one entry",
                  trust=("pinned Kani compiler and CBMC machine model",
                         "owner witnesses cover commit, epoch/space resolution, loss and expiry orchestration"))


if __name__ == "__main__":
    main()
