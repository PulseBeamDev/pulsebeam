"""Check the production data-v1 completion, placement and credit transitions."""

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


COMPLETION = "only an exact live assembly moves bytes and creates the matching receipt"
OBLIGATIONS = {
    "exact_completion": ((COMPLETION, "a completed slot cannot issue a second receipt"), (
        "a complete 64-fragment receipt is reachable", "unreliable completion is reachable",
        "one valid fragment missing on a live expectation", "exact expiry is reachable",
    )),
    "placement_and_credit": ((
        "only a new valid fragment changes the indexed byte range and bit",
        "every fragment has one distinct bit and its exact wire-offset span",
        "unit and byte admission are exact without wrapping",
    ), ("fresh fragment placement", "identical replay", "conflicting replay",
        "last full-size fragment", "exact credit fill", "one unit of credit over limit")),
}
FLAGS = ("--exact", "-Z", "unstable-options", "--unwind", "6")
COMPLETE = "unit.received != fragment_mask(unit.count)?"
EARLY = "(unit.received != fragment_mask(unit.count)? && !(reliable && unit.count == 2 && unit.received == 1))"


def std_guard(check, binding):
    file = check["location"]["file"]
    description = check["description"]
    function = check["function"]
    category = check["category"]
    # CBMC checks non-overlapping readable/writable byte slices before copying or
    # comparing. Successful unsupported-construct guards mean the panic helpers
    # and unallocated-memory branch were not reachable.
    return (
        category == "precondition" and function == "memcmp" and file == "<builtin-library-memcmp>"
        and description in ("memcmp region 1 readable", "memcpy region 2 readable")
    ) or (
        category == "pointer" and function == "memcpy" and file == "<builtin-library-memcpy>"
        and description.startswith("same object violation in ")
    ) or (
        category == "precondition_instance" and function == "std::ptr::copy_nonoverlapping::<u8>"
        and file.endswith("/core/src/ptr/mod.rs")
        and description in ("memcpy src/dst overlap", "memcpy source region readable", "memcpy destination region writeable")
    ) or (
        category == "array_bounds" and function == "placement_and_credit" and file == str(binding.source)
        and description == "index out of bounds: the length is less than or equal to the given index"
    ) or (category == "unsupported_construct" and (
        function == "core::panicking::panic_nounwind_fmt::runtime" and file.endswith("/core/src/panicking.rs")
        and description.startswith('call to foreign "Rust" function `_RNvCskSgPeDzUGbv_7___rustc17rust_begin_unwind`')
        or function == "std::panic::Location::<'_>::caller" and file.endswith("/core/src/panic/location.rs")
        and description.startswith("caller_location is not currently supported by Kani.")
        or function == "kani::mem::cbmc::same_allocation" and file == "library/kani/src/lib.rs"
        and description == "Kani does not support reasoning about pointer to unallocated memory"
    ))


def infeasible_std_guard(check):
    function = check["function"]
    file = check["location"]["file"]
    description = check["description"]
    return check["category"] == "assertion" and (
        # Normalized nanos cannot enter Duration::new's normalization branch.
        function == "std::time::Duration::new" and file.endswith("/core/src/time.rs") and description in (
            "attempt to divide by zero", "attempt to calculate the remainder with a divisor of zero",
        ) or function == "std::fmt::Arguments::<'_>::from_str" and file.endswith("/core/src/fmt/mod.rs")
        and description == "attempt to shift left with overflow"
        # Slice allocation/alignment guards contain unreachable subtract branches.
        or function == "core::num::<impl usize>::abs_diff" and file.endswith("/core/src/num/uint_macros.rs")
        and description == "attempt to subtract with overflow"
        or function == "std::ptr::const_ptr::<impl *const ()>::is_aligned_to"
        and file.endswith("/core/src/ptr/const_ptr.rs") and description == "attempt to subtract with overflow"
    )


def check_obligations(result, report, binding, harness, *, early):
    checks, cost = check_report(report, binding, harness,
                                failure_type="assertion_failure" if early else None,
                                proven_guard=lambda check: std_guard(check, binding))
    assertions, covers = OBLIGATIONS[harness]
    rejected = []
    for category, descriptions in (("assertion", assertions), ("cover", covers)):
        for name in descriptions:
            failed = early and name == COMPLETION
            description = json.dumps(name) if category == "assertion" else name
            status = "Failure" if failed else "Success" if category == "assertion" else "Satisfied"
            items = named_checks(checks, binding.source, harness, category, description)
            require(len(items) == 1 and items[0]["status"] == status,
                    f"{harness}: expected one {status} {category}: {name}")
            if failed:
                rejected.extend(items)
    require(result.returncode == int(early), f"{harness}: unexpected Kani exit status")
    require(any(check["location"]["file"] == str(binding.leaf) for check in checks),
            f"{harness}: no checks linked to the shipped assembly source")
    unresolved = [check for check in checks
                  if check["status"] != ("Satisfied" if check["category"] == "cover" else "Success")
                  and not (check["status"] == "Unreachable" and infeasible_std_guard(check))
                  and check not in rejected]
    require(not unresolved, f"{harness}: unexpected obligations: {unresolved}")
    return cost


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    add_tool_arguments(parser, "harness", "leaf", "adapter")
    args = parser.parse_args()
    root = Path(os.environ["TEST_TMPDIR"]).absolute()
    receipts = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]).absolute()
    bin_dir, env = stage_toolchain(args, root, receipts)
    digests = tuple(map(sha256, (args.harness, args.leaf, args.adapter)))
    source_text = args.leaf.read_text()
    require(source_text.count(COMPLETE) == 1, "missing or ambiguous exact completion guard")
    cost = {}

    for harness, early in (("exact_completion", False), ("placement_and_credit", False), ("exact_completion", True)):
        name = "one-missing" if early else harness
        cwd = root / name
        cwd.mkdir()
        source, leaf = (cwd / path.name for path in (args.harness, args.leaf))
        shutil.copyfile(args.harness, source)
        if early:
            leaf.write_text(source_text.replace(COMPLETE, EARLY))
        else:
            shutil.copyfile(args.leaf, leaf)
        binding = Binding(source, leaf, digests[0], sha256(leaf) if early else digests[1], ((args.adapter, digests[2]),))
        output = receipts / f"{name}.json"
        require(not output.exists(), f"{name}: refusing to reuse a report")
        result = measure(
            [bin_dir / "kani", source, "--harness", harness, *FLAGS, "--export-json", output],
            role=name, cwd=cwd, env=env,
        )
        record(receipts, name, result)
        require(output.is_file(), f"{name}: Kani did not export a verification report")
        measured = check_obligations(result, json.loads(output.read_text()), binding, harness, early=early)
        if not early:
            cost.update({f"{harness}_{metric}": value for metric, value in measured.items()})

    base = "agents/pulsebeam-agent-core"
    paths = (f"{base}/qa/data_assembly_proof.rs", f"{base}/src/data_v1/assembly.rs", f"{base}/src/data_v1.rs")
    identity = proof_identity(
        owner="//agents/pulsebeam-agent-core:data_assembly_proof", engine="kani",
        sources=dict(zip(paths, digests, strict=True)),
        features=(*FLAGS, TRIPLE, env["RUSTFLAGS"], *OBLIGATIONS),
        tools={"kani": "0.68.0", "cbmc": "6.11.0", "rustc": RUSTC, "solver": "cadical"},
        properties=tuple(property_name for assertions, covers in OBLIGATIONS.values()
                         for property_name in (*assertions, *covers)),
    )
    write_receipt(receipts, identity,
                  domain=("all completion masks/counts and deadlines, wire fragment indices/lengths, and credit counters; "
                          "exact byte-copy behavior in a two-fragment symbolic buffer"),
                  trust=("Kani compiler and CBMC machine model",
                         "wire decoder validates fragment geometry, and subscriber/channel adapters select exact live binding and unit",
                         "receipt attests local assembly, not app consumption or an arbitrary peer's honesty"), cost=cost)


if __name__ == "__main__":
    main()
