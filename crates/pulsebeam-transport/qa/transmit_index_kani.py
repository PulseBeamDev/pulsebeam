"""Verify the shipping transport counter, WAN positions, and exact-write evidence."""

import argparse
import json
import os
from pathlib import Path

from host_contract import (
    Binding, RUSTC, TRIPLE, add_tool_arguments, allocated_pointer_guard, check_report,
    named_checks, record, require, sha256, stage_toolchain,
)
from proof_receipt import candidate_sha256, proof_identity, write_receipt
from proof_resources import measure

SOURCES = {
    "harness": "qa/transmit_index_proof.rs",
    "counter": "src/dtls_srtp/srtp/srtcp_tx.rs",
    "index": "src/dtls_srtp/srtp/wan/index.rs",
    "write": "src/dtls_srtp/srtp/wan/write.rs",
}
ASSERTIONS = {
    "srtcp_write": (
        "SRTCP refuses at or above terminal without calling the writer",
        "SRTCP increments once on successful write only",
    ),
    "wan_window": (
        "WAN requires the aligned original-index half and preserves the full index",
        "WAN spends only the unused position in the correct half",
        "WAN changes exactly the selected bitmap bit on spend",
    ),
    "wan_distinct": ("WAN accepted originals are distinct for one transmit owner",),
    "wan_handoff": (
        "WAN only exact success commits and only definite zero returns the same pending item",
    ),
}
COVERS = {
    "srtcp_write": (
        "SRTCP last permitted success requested", "SRTCP terminal success requested",
        "SRTCP above-terminal success requested", "SRTCP permitted writer refusal requested",
    ),
    "wan_window": (
        "WAN last original index requested", "WAN lower unused half requested",
        "WAN wrong half requested", "WAN used position requested", "WAN misaligned start requested",
    ),
    "wan_distinct": ("WAN repeat of an accepted original requested", "WAN two accepted originals reached"),
    "wan_handoff": (
        "WAN exact unmarked write requested", "WAN exact ECT0 write requested",
        "WAN short write requested", "WAN over-counted write requested", "WAN definite zero requested",
        "WAN failure requested", "WAN MTU refusal requested", "WAN uncertain write requested",
    ),
}
# Each control modifies one staged shipping leaf in its own Kani invocation.
CONTROLS = (
    ("allow-terminal", "srtcp_write", 0, "counter", "*packets >= MAX_SRTCP_PACKETS",
     "*packets > MAX_SRTCP_PACKETS"),
    ("count-refusal", "srtcp_write", 1, "counter",
     "    let written = writer()?;\n    *packets = next;",
     "    *packets = next;\n    let written = writer()?;"),
    ("ignore-window-half", "wan_window", 0, "index", "position & !POSITION_MASK == start",
     "position & !0xffff == start & !0xffff"),
    ("do-not-spend", "wan_distinct", 0, "index", "*self.word |= self.mask;", ""),
    ("accept-short", "wan_handoff", 0, "write", "if bytes == wire_len", "if bytes <= wire_len"),
)
FLAGS = ("--exact", "-Z", "unstable-options", "--unwind", "2")
# Keep the full symbolic 512-word bitmap; avoid bit-blasting every cell.
ARRAY_FLAGS = ("--cbmc-args", "--arrays-uf-always")


def check_case(report, result, binding, harness, expected_failure):
    negative = expected_failure is not None
    checks, cost = check_report(report, binding, harness,
                                failure_type="assertion_failure" if negative else None,
                                proven_guard=allocated_pointer_guard)
    for assertion in ASSERTIONS[harness]:
        found = named_checks(checks, binding.source, harness, "assertion", json.dumps(assertion))
        expected = "Failure" if assertion == expected_failure else "Success"
        require(len(found) == 1 and found[0]["status"] == expected,
                f"{harness}: expected {expected} for {assertion}")
    for cover in COVERS[harness]:
        found = named_checks(checks, binding.source, harness, "cover", cover)
        require(len(found) == 1 and found[0]["status"] == "Satisfied",
                f"{harness}: required cover not reached: {cover}")
    require(result.returncode == int(negative), f"{harness}: unexpected process status")
    failures = [check for check in checks if check["status"] == "Failure"]
    require(len(failures) == int(negative) and all(
        check["status"] == ("Satisfied" if check["category"] == "cover" else "Success")
        or check in failures for check in checks
    ), f"{harness}: unresolved check: {[(c['description'], c['status']) for c in checks if c['status'] not in ('Success', 'Satisfied')]}")
    return cost


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    add_tool_arguments(parser, *SOURCES)
    args = parser.parse_args()
    root = Path(os.environ["TEST_TMPDIR"]).absolute()
    receipts = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]).absolute()
    bin_dir, env = stage_toolchain(args, root, receipts)
    inputs = {key: getattr(args, key) for key in SOURCES}
    digests = {key: sha256(path) for key, path in inputs.items()}

    def verify(name, harness, control=None):
        cwd = root / name
        cwd.mkdir()
        staged = {key: cwd / path.name for key, path in inputs.items()}
        expected = digests.copy()
        expected_failure = None
        if control:
            number, leaf, old, new = control
            expected_failure = ASSERTIONS[harness][number]
        else:
            leaf = None
        for key, path in inputs.items():
            content = path.read_bytes()
            if key == leaf:
                require(content.count(old.encode()) == 1, f"{name}: missing unique control anchor")
                content = content.replace(old.encode(), new.encode())
            staged[key].write_bytes(content)
        if leaf:
            expected[leaf] = sha256(staged[leaf])
            require(expected[leaf] != digests[leaf], f"{name}: control did not change input")
        source = staged["harness"]
        binding = Binding(source, staged["counter"], expected["harness"], expected["counter"],
                          tuple((staged[k], expected[k]) for k in ("index", "write")))
        require(binding.matches(), f"{name}: staged proof input does not match")
        output = receipts / f"{name}.json"
        require(not output.exists(), f"{name}: refusing to reuse a report")
        flags = ARRAY_FLAGS if harness == "wan_window" else ()
        result = measure(
            [bin_dir / "kani", source, "--harness", harness, *FLAGS, "--export-json", output, *flags],
            role=name, cwd=cwd, env=env,
        )
        record(receipts, name, result)
        require(output.is_file(), f"{name}: Kani did not export a report")
        return check_case(json.loads(output.read_text()), result, binding, harness, expected_failure)

    cost = {}
    for harness in ASSERTIONS:
        cost.update({f"{harness}_{key}": value for key, value in verify(harness, harness).items()})
    for name, harness, *control in CONTROLS:
        cost.update({f"{name}_{key}": value for key, value in verify(name, harness, control).items()})

    identity = proof_identity(
        owner="//crates/pulsebeam-transport:srtp_transmit_index_numeric_proof", engine="kani",
        sources={f"crates/pulsebeam-transport/{path}": digests[key] for key, path in SOURCES.items()}
        | {"crates/pulsebeam-transport/qa/transmit_index_kani.py": sha256(Path(__file__))},
        features=(*FLAGS, TRIPLE, env["RUSTFLAGS"], "wan_window: " + " ".join(ARRAY_FLAGS)),
        tools={"kani": "0.68.0", "cbmc": "6.11.0", "rustc": RUSTC, "solver": "cadical"},
        properties=tuple(prop for case in ASSERTIONS for prop in (*ASSERTIONS[case], *COVERS[case]))
        + tuple(f"control {name} fails only: {ASSERTIONS[harness][number]}"
                for name, harness, number, *_ in CONTROLS),
    )
    write_receipt(receipts, identity,
                  domain="arbitrary u32 SRTCP counts and typed write results; arbitrary WAN index,"
                  " sequence, bitmap word, and typed handoff outcomes; pairs under one fixed transmit owner",
                  trust=("pinned Kani compiler and CBMC machine model",
                         "owner tests cover the shipping adapter and path wiring; no traffic or encryption is modeled"),
                  cost=cost)
    print(f"proof receipt: {candidate_sha256(identity)}")


if __name__ == "__main__":
    main()
