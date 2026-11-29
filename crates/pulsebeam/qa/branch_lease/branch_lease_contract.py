"""Exhaust the branch lease model and qualify named reachability controls."""

import argparse
from dataclasses import replace
import os
from pathlib import Path
import re

from admission_model_contract import Check, TRACE_STATE, parse, publish, require, run


SAFETY = ("TypeOK", "LeaseOwnership", "ExactBranchAck", "AuthorizedSend", "ProtectedOverlap")


def require_trace(result, *expected):
    observed, _, elapsed_ms = result
    events, _ = parse(observed.log)
    actions = [match[1] for event in events if event.code == TRACE_STATE
               if (match := re.search(r"<([A-Za-z]\w*)\b", event.payload.splitlines()[0]))]
    remaining = iter(actions)
    require(all(action in remaining for action in expected),
            f"expected {expected} in TLC trace, got {actions}")
    return elapsed_ms


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tlc", type=lambda path: Path(path).resolve())
    parser.add_argument("model", type=lambda path: Path(path).resolve())
    args = parser.parse_args()
    output = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    safe = Check(
        "branch-lease", "BranchLease", SAFETY,
        property="LeaseContract", specification="FairSpec", check_deadlock=False,
        constants="CONSTANTS\n    AcceptPreviousBranchAck = FALSE",
    )
    result = run(args.tlc, args.model, output, safe)
    safety_only = replace(safe, property=None, specification="Spec")

    def control(name, violated, actions, *, mutant=False):
        check = replace(safety_only, name=name, violation=violated,
                        invariants=SAFETY if mutant else (*SAFETY, violated),
                        constants=safe.constants.replace("FALSE", "TRUE") if mutant else safe.constants)
        elapsed = require_trace(run(args.tlc, args.model, output, check), *actions)
        print(f"{name}: {elapsed} ms")

    control("shared-upstream", "NoSharedUpstreamWitness",
            ("StageReceive", "StageUpstream", "AcceptUpstreamAck", "AcceptAck", "AcceptAck"))
    control("last-release", "NoLastReleaseWitness", ("AcceptAck", "DropDemand"))
    control("overlap-recovery", "NoRecoveredOverlapWitness",
            ("BeginOverlap", "Crash", "Restart", "AcceptAck", "FinishOverlap"))
    control("wrong-ack-refusal", "NoWrongAckRefusalWitness",
            ("BeginOverlap", "StageReceive", "Crash", "Restart", "StageReceive", "AcceptUpstreamAck"))
    control("previous-branch-ack", "ExactBranchAck",
            ("AcceptAck", "BeginOverlap", "StageReceive", "AcceptUpstreamAck", "AcceptAck"), mutant=True)
    publish(output, "branch_lease_model", safe, result, assumptions=(
        "one publication, two viewers, a shared relay, one alternate gateway and one crash/epoch rollover",
        "weak fairness of each eligible receive stage and exact ACK acceptance, upstream and downstream",
        "stable wanted, available, unpressured leg for conditional recovery; no fairness of faults or pressure",
        "proof of model state and send eligibility only; no implementation refinement or packet delivery",
    ))
    print(f"branch-lease: {result[2]} ms")


if __name__ == "__main__":
    main()
