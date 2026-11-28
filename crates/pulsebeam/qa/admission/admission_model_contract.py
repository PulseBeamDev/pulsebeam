"""Qualify the finite admission model, its reached witness, and its weak-rule control."""

import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile


DOMAIN = """\
SPECIFICATION Spec
CHECK_DEADLOCK FALSE
CONSTANTS
    Peers = {peerA, peerB}
    CutoffShards = {shardA, shardB}
    Candidates = {candidateA, candidateB}
    Incumbent = incumbent
    None = absent
"""
SAFETY = ["TypeOK", "ReservationMatchesSelected", "CommittedWithReservation", "ExclusivePhysicalOwner"]


def run(tlc, model, output, name, *, weak=False, additional=(), violation=None):
    with tempfile.TemporaryDirectory(prefix="pulsebeam-admission-") as temp:
        root = Path(temp)
        shutil.copyfile(model, root / model.name)
        config = root / "Model.cfg"
        config.write_text(DOMAIN + "    AllowPrematureCommit = " + ("TRUE\n" if weak else "FALSE\n")
                          + "INVARIANTS " + " ".join([*SAFETY, *additional]) + "\n")
        result = subprocess.run([tlc, "-workers", "1", "-fp", "0", "-config", config.name, model.stem],
                                cwd=root, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                timeout=45)
        (output / f"{name}.log").write_text(result.stdout)
        if violation is None:
            matched = result.returncode == 0 and "No error has been found." in result.stdout
        else:
            names = re.findall(r"^Error: Invariant (\w+) is violated\.$", result.stdout, flags=re.MULTILINE)
            matched = result.returncode == 12 and names == [violation]
        if not matched:
            raise AssertionError(f"{name}: unexpected TLC exit {result.returncode}\n{result.stdout}")
        print(f"{name}: " + (f"reached {violation}" if violation else "all invariants hold"))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tlc", type=Path)
    parser.add_argument("model", type=Path)
    args = parser.parse_args()
    output = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    tlc, model = args.tlc.resolve(), args.model.resolve()
    run(tlc, model, output, "safe")
    run(tlc, model, output, "positive-witness", additional=("FullWitnessNotReached",),
        violation="FullWitnessNotReached")
    run(tlc, model, output, "premature-commit", weak=True, violation="ExclusivePhysicalOwner")


if __name__ == "__main__":
    main()
