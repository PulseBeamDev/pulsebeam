"""Check the shipping Association output fold over typed local engine results."""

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


OWNER = "//crates/pulsebeam-dtls:association_state_proof"
HARNESS = "association_poll_authority"
ASSERTION = "Association poll agrees with the authority contract"
COVERS = (
    "pre-auth offer later exported",
    "pin mismatch discards pending offer and stays closed",
    "peer close with pending offer",
    "local discard after Connected before export",
    "repeated negotiation fails closed",
    "wrong WAN profile fails closed",
    "premature application fails closed",
    "repeated handshake after Connected",
)
FLAGS = ("--harness", HARNESS, "--exact", "-Z", "unstable-options", "--unwind", "7")
DOMAIN = (
    "all six-step traces of typed local Association poll inputs and local discard from fresh state, "
    "for datagrams, negotiated SRTP, and exact Fabric WAN profile policy; "
    "two symbolic profile classes and two opaque exporter labels"
)


def panic_guard(check):
    # Accept only these pinned compiler panic helpers, and only when check_report
    # proves neither unsupported call can execute.
    if check["category"] != "unsupported_construct":
        return False
    function, file, description = check["function"], check["location"]["file"], check["description"]
    return (
        function == "core::panicking::panic_nounwind_fmt::runtime"
        and file.endswith("/core/src/panicking.rs")
        and description.startswith('call to foreign "Rust" function `_RNvCskSgPeDzUGbv_7___rustc17rust_begin_unwind`')
    ) or (
        function == "std::panic::Location::<'_>::caller"
        and file.endswith("/core/src/panic/location.rs")
        and description.startswith("caller_location is not currently supported by Kani.")
    )


def infeasible_formatting_guard(check):
    # Overflow in the diagnostic formatter is unreachable with the panic branch.
    return (check["status"] == "Unreachable" and check["category"] == "assertion"
            and check["function"] == "std::fmt::Arguments::<'_>::from_str"
            and check["location"]["file"].endswith("/core/src/fmt/mod.rs")
            and check["description"] == "attempt to shift left with overflow")


def check_obligations(report, result, binding, *, bypass_pin):
    checks, cost = check_report(
        report, binding, HARNESS, failure_type="assertion_failure" if bypass_pin else None,
        proven_guard=panic_guard,
    )

    def obligation(category, description, status):
        found = named_checks(checks, binding.source, HARNESS, category, description)
        require(len(found) == 1 and found[0]["status"] == status,
                f"expected one {status} {category}: {description}")
        return found[0]

    assertion = obligation("assertion", ASSERTION, "Failure" if bypass_pin else "Success")
    for cover in COVERS:
        obligation("cover", cover, "Satisfied")
    require(any(check["location"]["file"] == str(binding.leaf) for check in checks),
            "missing checks from the shipping output fold")
    require(result.returncode == int(bypass_pin), "unexpected Kani exit status")
    for check in checks:
        expected = "Satisfied" if check["category"] == "cover" else "Success"
        require(check["status"] == expected or infeasible_formatting_guard(check)
                or (bypass_pin and check == assertion),
                f"unresolved or unexpected Kani obligation: {check}")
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

    for name in ("shipping", "bypass-pin"):
        bypass_pin = name == "bypass-pin"
        cwd = root / name
        cwd.mkdir()
        source, leaf = (cwd / path.name for path in (args.harness, args.leaf))
        shutil.copyfile(args.harness, source)
        shutil.copyfile(args.leaf, leaf)
        require(sha256(leaf) == leaf_sha, "staged output fold differs from shipping source")
        if bypass_pin:
            gate = "self.peer_verified\n            && self.handshake_complete"
            text = leaf.read_text()
            require(text.count(gate) == 1, "could not identify the readiness pin gate for the control")
            leaf.write_text(text.replace(gate, "self.handshake_complete"))
        binding = Binding(source, leaf, harness_sha, sha256(leaf) if bypass_pin else leaf_sha,
                          ((args.adapter, adapter_sha),))
        require(binding.matches(), f"{name}: staged proof inputs changed")
        output = receipts / f"{name}.json"
        require(not output.exists(), f"{name}: refusing to reuse a report")
        result = measure([bin_dir / "kani", source, *FLAGS, "--export-json", output], name, cwd=cwd, env=env)
        record(receipts, name, result)
        require(output.is_file(), f"{name}: missing Kani report")
        measured = check_obligations(json.loads(output.read_text()), result, binding, bypass_pin=bypass_pin)
        cost.update({f"{name}_{metric}": value for metric, value in measured.items()})

    identity = proof_identity(
        owner=OWNER, engine="kani",
        sources={
            "crates/pulsebeam-dtls/qa/association_state_proof.rs": harness_sha,
            "crates/pulsebeam-dtls/src/association_output.rs": leaf_sha,
            "crates/pulsebeam-dtls/src/lib.rs": adapter_sha,
        },
        features=(*FLAGS, TRIPLE, env["RUSTFLAGS"], "control=bypass-pin"),
        tools={"kani": "0.68.0", "cbmc": "6.11.0", "rustc": RUSTC, "solver": "cadical"},
        properties=(ASSERTION, *COVERS, "bypass-pin fails the authority assertion"),
    )
    write_receipt(receipts, identity, domain=DOMAIN, cost=cost, trust=(
        "Kani compiler and CBMC machine model",
        "typed results only; Association adapter and close/error forwarding reviewed separately",
        "no claim about dimpl, crypto, packet parsing, or transport installation",
    ))


if __name__ == "__main__":
    main()
