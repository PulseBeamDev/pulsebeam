"""Check Kani's negotiated-mask and WAN window proofs against shipped Rust leaves."""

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

CLAIMS = {
    "required_bits": (
        ("exact required capability intersection",),
        ("highest bit supported", "highest required bit unknown"),
    ),
    "window_coordinates": (
        ("exact aligned window start", "exact low sequence bits",
         "exact full position in the selected half-window"),
        ("final position without overflow", "rollover rejected in previous window",
         "rollover admitted in next window"),
    ),
    "window_policy": (
        ("exact WAN form and registry bit boundaries",),
        ("all registered IDs allowed by bit gate", "hop extension not in emission mask"),
    ),
}
FLAGS = ("--exact", "-Z", "unstable-options")
PATHS = (
    "qa/fabric_projection_proof.rs",
    "src/fabric/packet/negotiation.rs",
    "src/fabric/wan/window_bits.rs",
)


def stage(cwd, inputs, digests, *, missing_high_bit=False):
    staged = tuple(cwd / path for path in PATHS)
    for source, dest in zip(inputs, staged, strict=True):
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, dest)
    source, negotiation, window_bits = staged
    if missing_high_bit:
        original = negotiation.read_text()
        require(original.count("a_required | b_required") == 1, "missing required-bit control anchor")
        negotiation.write_text(original.replace("a_required | b_required", "a_required | (b_required & 0x7fff)"))
        digests = (digests[0], sha256(negotiation), digests[2])
    return Binding(source, negotiation, *digests[:2], ((window_bits, digests[2]),))


def evaluate(bin_dir, env, receipts, name, harness, binding, *, negative=False):
    report = receipts / f"{name}.json"
    require(binding.matches() and not report.exists(), f"{name}: wrong proof inputs")
    result = measure(
        [bin_dir / "kani", binding.source, "--harness", harness, *FLAGS, "--export-json", report],
        role=name, cwd=binding.source.parent, env=env,
    )
    record(receipts, name, result)
    require(result.returncode == int(negative) and report.is_file(), f"{name}: wrong Kani outcome")
    return check_report(json.loads(report.read_text()), binding, harness,
                        failure_type="assertion_failure" if negative else None)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    add_tool_arguments(parser, "harness", "negotiation", "window-bits")
    args = parser.parse_args()
    root = Path(os.environ["TEST_TMPDIR"]).absolute()
    receipts = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]).absolute()
    bin_dir, env = stage_toolchain(args, root, receipts)
    inputs = (args.harness, args.negotiation, args.window_bits)
    digests = tuple(map(sha256, inputs))
    cost = {}

    for harness, (assertions, covers) in CLAIMS.items():
        binding = stage(root / harness, inputs, digests)
        checks, measured = evaluate(bin_dir, env, receipts, harness, harness, binding)
        for category, names, status in (("assertion", map(json.dumps, assertions), "Success"),
                                        ("cover", covers, "Satisfied")):
            for name in names:
                found = named_checks(checks, binding.source, harness, category, name)
                require(len(found) == 1 and found[0]["status"] == status,
                        f"{harness}: missing {status} for {category} {name}")
        for check in checks:
            status = "Satisfied" if check["category"] == "cover" else "Success"
            require(check["status"] == status, f"{harness}: unresolved obligation: {check}")
        cost.update({f"{harness}_{key}": value for key, value in measured.items()})

    control = "dropped_required_high_bit"
    harness = "required_bits"
    binding = stage(root / control, inputs, digests, missing_high_bit=True)
    checks, _ = evaluate(bin_dir, env, receipts, control, harness, binding, negative=True)
    expected = named_checks(checks, binding.source, harness, "assertion", json.dumps(CLAIMS[harness][0][0]))
    require(len(expected) == 1 and [check for check in checks if check["status"] == "Failure"] == expected
            and all(check["status"] in {"Failure", "Success", "Satisfied"} for check in checks),
            f"{control}: did not refute exactly the required capability intersection")

    identity = proof_identity(
        owner="//crates/pulsebeam-core:fabric_projection_bits", engine="kani",
        sources={f"crates/pulsebeam-core/{path}": digest
                 for path, digest in zip(PATHS, digests, strict=True)},
        features=(*FLAGS, TRIPLE, env["RUSTFLAGS"], *CLAIMS),
        tools={"kani": "0.68.0", "cbmc": "6.11.0", "rustc": RUSTC, "solver": "cadical"},
        properties=tuple(f"{name}: {claim}" for name, (assertions, covers) in CLAIMS.items()
                         for claim in (*assertions, *covers)),
    )
    write_receipt(
        receipts, identity, cost=cost,
        domain="all u16 capability masks, all u8 forms/u16 emissions, and all u64 positions/starts and u16 RTP sequences",
        trust=("Kani compiler and CBMC machine model", "scalar projection leaves only; codec wiring and byte layout use core unit_tests"),
    )


if __name__ == "__main__":
    main()
