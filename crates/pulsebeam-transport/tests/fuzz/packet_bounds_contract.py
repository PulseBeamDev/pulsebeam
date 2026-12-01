"""Verify staged RTP and RTCP parsers and iterators on the declared finite domains."""

import argparse
import json
import os
from pathlib import Path
import shutil

from host_contract import (
    Binding, RUSTC, TRIPLE, add_tool_arguments, allocated_pointer_guard, check_report,
    record, require, sha256, stage_toolchain,
)
from proof_receipt import proof_identity, write_receipt
from proof_resources import measure

BASE = (
    "exact acceptance and error partition",
    "exact payload and padding range",
    "exact field projection in network order",
)
EXTENSIONS = (
    "exact recognized profile dispatch",
    "exact extension transition and value span",
    "iterator stops or strictly consumes its bounded suffix",
)
EXTENSION_COVERS = ("extension element fits exactly", "incomplete extension refused")
CASES = {
    "short_datagrams": (4, (*BASE, "short extension yields no elements"), (
        "minimal header accepted", "complete length rejected", "empty extension accepted",
    )),
    "csrc_and_padding": (4, BASE, (
        "all CSRCs and maximum padding fit", "padding rejected independently of CSRC length",
        "partial CSRC list rejected",
    )),
    "extension_one_byte": (4, EXTENSIONS, EXTENSION_COVERS),
    "extension_two_byte": (4, EXTENSIONS, EXTENSION_COVERS),
    "compound_iteration": (5, (
        "only the empty input fails compound construction",
        "exact member error or body span and fields",
        "cursor and report count match exact progress or terminal framing error",
        "end of iteration stays terminal",
    ), (
        "multiple members accepted",
        "trailing partial header terminates",
        "trailing partial body terminates",
        "nonfinal padding rejected",
        "final padding accepted",
        "accepted member follows rejected framed member",
    )),
}
DOMAINS = {
    "short_datagrams": "all strings of length 0..16",
    "csrc_and_padding": "RTP v2 without extensions at lengths 12..327, all fifteen CSRCs and padding through 255",
    "extension_one_byte": "profile 0xBEDE; any tag octet and remaining extent from 0 through 16 KiB",
    "extension_two_byte": "all two-byte appbits and tag/length octets; remaining extent from 0 through 16 KiB",
    "compound_iteration": "all strings of length 0..16, up to four framed RTCP members",
}
LEAF = "crates/pulsebeam-transport/src/dtls_srtp/packet.rs"
HARNESS = "crates/pulsebeam-transport/tests/fuzz/"


def qualify(result, report, binding, harness, assertions, covers):
    require(result.returncode == 0 and report.is_file(), f"{harness}: missing successful Kani report")
    checks, cost = check_report(json.loads(report.read_text()), binding, harness,
                                proven_guard=allocated_pointer_guard)
    require(any(check["location"]["file"] == str(binding.leaf) for check in checks),
            f"{harness}: staged parser was not checked")
    for names, category, status in ((assertions, "assertion", "Success"), (covers, "cover", "Satisfied")):
        for name in names:
            description = json.dumps(name) if category == "assertion" else name
            found = [check for check in checks if check["location"]["file"] == str(binding.source)
                     and check["category"] == category and check["description"] == description]
            require(found and all(check["status"] == status for check in found),
                    f"{harness}: missing or unreached {category} {name!r}")
    require(all(check["status"] == "Satisfied" if check["category"] == "cover" else
                check["status"] in ("Success", "Unreachable") for check in checks),
            f"{harness}: failed or unresolved obligation")
    return cost


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    add_tool_arguments(parser, "harness", "leaf")
    parser.add_argument("--case", required=True, choices=CASES)
    args = parser.parse_args()
    root = Path(os.environ["TEST_TMPDIR"]).absolute()
    receipts = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]).absolute()
    bin_dir, env = stage_toolchain(args, root, receipts)
    originals = (args.harness, args.leaf)
    digests = tuple(map(sha256, originals))
    harness = args.case
    unwind, assertions, covers = CASES[harness]
    flags = ("--harness", harness, "--exact", "-Z", "unstable-options", "--unwind", str(unwind))
    cwd = root / harness
    cwd.mkdir()
    source, leaf = (cwd / path.name for path in originals)
    for original, staged in zip(originals, (source, leaf), strict=True):
        shutil.copyfile(original, staged)
    binding = Binding(source, leaf, *digests)
    output = receipts / f"{harness}.json"
    require(not output.exists() and binding.matches(), f"{harness}: proof inputs are not fresh")
    result = measure(
        [bin_dir / "kani", source, *flags, "--export-json", output],
        role=harness, cwd=cwd, env=env,
    )
    record(receipts, harness, result)
    cost = qualify(result, output, binding, harness, assertions, covers)
    rtcp = harness == "compound_iteration"
    prefix, name = ("rtcp", "rtcp_compound_proof.rs") if rtcp else ("rtp", "rtp_bounds_proof.rs")
    identity = proof_identity(
        owner=f"//crates/pulsebeam-transport:{prefix}_{harness}_proof", engine="kani",
        sources=dict(zip((HARNESS + name, LEAF), digests, strict=True)),
        features=(*flags, TRIPLE, env["RUSTFLAGS"]),
        tools={"kani": "0.68.0", "cbmc": "6.11.0", "rustc": RUSTC, "solver": "cadical"},
        properties=tuple(f"{harness}: {claim}" for claim in (*assertions, *covers)),
    )
    if rtcp:
        assumptions = ("native owner checks the 256/257-member limit outside this bounded proof",)
    elif harness.startswith("extension_"):
        assumptions = ("the shared element step processes any remaining suffix; "
                       "native owner tests packet extent, repeated iteration and byte extraction",)
    else:
        assumptions = ("no nonempty extension block fits this partition",)
    write_receipt(receipts, identity, cost=cost, domain=DOMAINS[harness],
                  trust=("Kani compiler and CBMC machine model", *assumptions))


if __name__ == "__main__":
    main()
