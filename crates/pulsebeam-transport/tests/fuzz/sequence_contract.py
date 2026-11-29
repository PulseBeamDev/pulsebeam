"""Prove the shared RTP sequence predicate over all two-octet inputs."""

import argparse
import json
import os
from pathlib import Path
import shutil

from host_contract import (
    Binding, RUSTC, TRIPLE, add_tool_arguments, check_report, named_checks,
    record, require, run, sha256, stage_toolchain,
)
from proof_receipt import proof_identity, write_receipt


HARNESS = "rtp_sequence_byte_order"
SEQUENCE = "RTP sequence octets match network order"
TRUNCATED = "truncated RTP header is rejected"
COVER = "distinct sequence octets reached"
DOMAIN = "all 65,536 sequence octet pairs in a fixed RTP v2 header and its 11-byte prefix"
UNWIND = 4


def allocated_pointer_guard(check):
    # Despite its category, this successful Kani-library assertion proves the
    # unallocated-memory case cannot occur in the slice operations we exercise.
    return (check["category"] == "unsupported_construct"
            and check["function"] == "kani::mem::cbmc::same_allocation"
            and check["location"]["file"] == "library/kani/src/lib.rs"
            and check["description"] == "Kani does not support reasoning about pointer to unallocated memory")


def check_sequence_report(report, result, binding, *, reversed_order):
    checks, cost = check_report(report, binding, HARNESS,
                                failure_type="assertion_failure" if reversed_order else None,
                                proven_guard=allocated_pointer_guard)

    def obligation(category, description, status):
        found = named_checks(checks, binding.source, HARNESS, category, description)
        require(len(found) == 1 and found[0]["status"] == status,
                f"expected exactly one {status} {category}: {description}")
        return found[0]

    sequence = obligation("assertion", json.dumps(SEQUENCE), "Failure" if reversed_order else "Success")
    obligation("assertion", json.dumps(TRUNCATED), "Success")
    obligation("cover", COVER, "Satisfied")
    require(any(check["location"]["file"] == str(binding.leaf) for check in checks),
            "Kani did not check the staged transport parser")
    require(any(check["location"]["file"] == str(binding.extra_sources[0][0]) for check in checks),
            "Kani did not check the shared predicate")
    require(result.returncode == int(reversed_order), "unexpected Kani exit status")

    def outside_fixed_header(check):
        # Header bit 0x10 is clear, so extension validation is outside this proof.
        return (check["status"] == "Unreachable" and check["category"] == "assertion"
                and check["function"] == "packet_leaf::validate_extension_elements"
                and check["location"]["file"] == str(binding.leaf)
                and check["description"] == "attempt to shift right with overflow")

    require(all(
        (check["status"] == "Satisfied" if check["category"] == "cover" else check["status"] == "Success")
        or outside_fixed_header(check)
        or (reversed_order and check == sequence) for check in checks
    ), "the packet harness reported an unresolved or unexpected failed obligation")
    return cost


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    add_tool_arguments(parser, "harness", "leaf", "predicate")
    args = parser.parse_args()
    root = Path(os.environ["TEST_TMPDIR"]).absolute()
    receipts = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]).absolute()
    bin_dir, env = stage_toolchain(args, root, receipts)
    originals = (args.harness, args.leaf, args.predicate)
    digests = tuple(map(sha256, originals))
    flags = ["--harness", HARNESS, "--exact", "-Z", "unstable-options", "--unwind", str(UNWIND)]

    for name in ("network-order", "reversed-order"):
        reversed_order = name == "reversed-order"
        cwd = root / name
        cwd.mkdir()
        source, leaf, predicate = (cwd / path.name for path in originals)
        for original, staged in zip(originals, (source, leaf, predicate), strict=True):
            shutil.copyfile(original, staged)
        binding = Binding(source, leaf, *digests[:2], ((predicate, digests[2]),))
        require(binding.matches(), "could not stage the declared packet proof inputs")
        output = receipts / f"{name}.json"
        require(not output.exists(), f"{name}: refusing to reuse a report")
        proof_env = env | ({"RUSTFLAGS": f"{env['RUSTFLAGS']} --cfg packet_reverse_order"} if reversed_order else {})
        result = run([bin_dir / "kani", source, *flags, "--export-json", output], cwd, proof_env)
        record(receipts, name, result)
        require(output.is_file(), f"{name}: Kani did not export a verification report")
        measured = check_sequence_report(json.loads(output.read_text()), result, binding, reversed_order=reversed_order)
        if not reversed_order:
            cost = measured

    paths = (
        "crates/pulsebeam-transport/tests/fuzz/sequence_proof.rs",
        "crates/pulsebeam-transport/src/dtls_srtp/packet.rs",
        "crates/pulsebeam-transport/tests/fuzz/sequence_predicate.rs",
    )
    identity = proof_identity(
        owner="//crates/pulsebeam-transport:packet_sequence_proof", engine="kani",
        sources=dict(zip(paths, digests, strict=True)),
        features=(*flags, TRIPLE, env["RUSTFLAGS"]),
        tools={"kani": "0.68.0", "cbmc": "6.11.0", "rustc": RUSTC, "solver": "cadical"},
        properties=(SEQUENCE, TRUNCATED, COVER),
    )
    write_receipt(receipts, identity, domain=DOMAIN,
                  trust=("Kani compiler and CBMC machine model",
                         "audited Kani allocation guard; fixed header excludes extensions"), cost=cost)


if __name__ == "__main__":
    main()
