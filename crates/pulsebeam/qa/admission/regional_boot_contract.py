"""Check the regional boot model and bind its finite decisions to shipped Rust."""

import argparse
from dataclasses import replace
import hashlib
import os
from pathlib import Path
import re

from admission_model_contract import Check, publish, require, run
from proof_resources import measure


SAFETY = ("TypeOK", "OwnerAgreement", "DurablePublication", "MonotoneAuthority")
WITNESSES = ("NoDelayedFullWitness", "NoClosedLaneWitness", "NoAmbiguousWitness", "NoRecoveryWitness")
MODEL = "RegionalBoot"
OWNER_PROBE = "cluster::admission::handoff_tests::regional_boot_model_owner_table"
HANDOFF = "cluster::admission::handoff_tests::regional_boot_delayed_delivery_survives_reopen"


def exact_test(binary, test):
    # Keep roles within the helper's 64-character limit without losing the full path's identity.
    leaf = test.rsplit("::", 1)[-1].replace("_", "-")
    suffix = hashlib.sha256(test.encode()).hexdigest()[:12]
    role = f"rust-{leaf[:46]}-{suffix}"
    result = measure([binary, "--exact", test, "--nocapture"], role, timeout=20, merge_stderr=True)
    print(result.stdout)
    require(result.returncode == 0 and re.search(r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", result.stdout, re.M),
            f"{test}: expected exactly one passing Rust test")
    return result.stdout


def owner_constants(output):
    decisions, applies = {}, {}
    for line in output.splitlines():
        if line.startswith("BOOT_FLOOR "):
            match = re.fullmatch(r"BOOT_FLOOR ([12]) ([012]) ([12]) ([12]) ([012])", line)
            require(match is not None, "malformed model decision row")
            *key, value = map(int, match.groups())
            require(tuple(key) not in decisions, "duplicate model decision row")
            decisions[tuple(key)] = value
        elif line.startswith("BOOT_APPLY "):
            match = re.fullmatch(r"BOOT_APPLY ([012]) ([12]) (true|false)", line)
            require(match is not None, "malformed model apply row")
            old, new, result = match.groups()
            key = (int(old), int(new))
            require(key not in applies, "duplicate model apply row")
            applies[key] = int(result == "true")
    require(set(decisions) == {(gen, pin, new, next_pin)
                               for gen, pin in ((1, 0), (1, 1), (1, 2), (2, 1), (2, 2))
                               for new in (1, 2) for next_pin in (1, 2)}, "incomplete model decision table")
    require(set(applies) == {(old, new) for old in (0, 1, 2) for new in (1, 2)}, "incomplete model apply table")

    def tla_table(rows):
        return "{" + ", ".join(str(int("".join(map(str, (*key, value)))))
                               for key, value in sorted(rows.items())) + "}"

    return f"    OwnerDecisions = {tla_table(decisions)}\n    OwnerApplies = {tla_table(applies)}"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("owner", type=lambda path: Path(path).absolute())
    parser.add_argument("--tlc", type=lambda path: Path(path).absolute())
    parser.add_argument("--model", type=lambda path: Path(path).absolute())
    args = parser.parse_args()
    if not args.tlc:
        exact_test(args.owner, HANDOFF)
        return
    output = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    constants = "CONSTANTS\n    StaleApply = FALSE\n" + owner_constants(exact_test(args.owner, OWNER_PROBE))
    safety = Check("safety", MODEL, SAFETY, constants=constants, specification="Safety")
    run(args.tlc, args.model, output, safety)
    for name in WITNESSES:
        run(args.tlc, args.model, output, replace(safety, name=name, invariants=(*SAFETY, name), violation=name))
    run(args.tlc, args.model, output, replace(safety, name="stale-apply", violation="MonotoneAuthority",
                                             constants=constants.replace("StaleApply = FALSE", "StaleApply = TRUE")))
    fair = replace(safety, name="conditional-direct-progress", property="ConditionalProgress", specification="Fair")
    result = run(args.tlc, args.model, output, fair)
    publish(output, "regional_boot_model", fair, result, assumptions=(
        "finite direct-lane table compared to shipped floor decision and RegionTree apply",
        "authenticated candidate, durable reopen to an old or new atomic image, no FIFO reordering",
        "stable storage and channel, recurring eligible target, eventual direct queue service",
        "discovery uses a separate nonblocking reservation and may starve under biased broker service",
        "does not assert immediate convergence of all services or persistent controller state",
    ))


if __name__ == "__main__":
    main()
