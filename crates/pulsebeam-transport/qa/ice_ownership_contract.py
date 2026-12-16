"""Check finite exact-owner transitions against the compiled production decision."""

from dataclasses import replace
import hashlib
import os
from pathlib import Path
import subprocess
import sys

from admission_model_contract import TLC_VERSION, Check, require, run
from proof_receipt import proof_identity, write_receipt
from proof_resources import measure


INVARIANTS = ("TypeOK", "LiveOwnerWasIssued", "ExactLookup", "TransitionAgreement")


def main():
    tlc, model, table, implementation, table_source = (Path(arg).resolve() for arg in sys.argv[1:])
    output = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    check = Check("ice_ownership", "IceOwnership", INVARIANTS, check_deadlock=False)
    control = replace(check, name="ice_ownership_overlap", invariants=("NoOverlapWitness",),
                      violation="NoOverlapWitness")
    imported = output / "IceOwnershipRust.tla"
    try:
        table_result = measure([table], "rust-ice-ownership-table", timeout=10)
    except subprocess.TimeoutExpired as error:
        if error.stderr:
            sys.stderr.buffer.write(error.stderr)
        raise
    if table_result.stderr:
        sys.stderr.write(table_result.stderr)
    table_result.check_returncode()
    imported.write_bytes(table_result.stdout.encode("utf-8"))
    observed, evidence, elapsed_ms = run(tlc, model, output, check, (imported,))
    control_run, _, control_ms = run(tlc, model, output, control, (imported,))
    require(evidence["distinct"] == 3249, "incomplete finite ownership state space")

    sources = {observed.source.name: observed.model_sha256,
               **{path.name: digest for path, digest in observed.dependencies}}
    for path in (implementation, table_source, Path(__file__)):
        sources[path.name] = hashlib.sha256(path.read_bytes()).hexdigest()
    for filename, result in (("Model.cfg", observed), ("ice_ownership_overlap.cfg", control_run)):
        sources[filename] = hashlib.sha256(result.config.encode()).hexdigest()
    identity = proof_identity(
        owner="//crates/pulsebeam-transport:ice_demux_proof", engine="tlc", sources=sources,
        features=("bfs", "workers=1", "fp=0", "check_deadlock=False"),
        tools={"tlc": TLC_VERSION}, properties=INVARIANTS + ("overlap_reachable",),
    )
    write_receipt(output, identity,
                  domain="Two independent binding slots, three generations per slot, one held command per slot",
                  trust=("TLC fingerprinting", "Distinct local identities represent exact owner equality",
                         "Caller serializes read/apply per slot; no network or credential model"),
                  cost={"generated": evidence["generated"], "distinct": evidence["distinct"],
                        "elapsed_ms": elapsed_ms + control_ms})


if __name__ == "__main__":
    main()
