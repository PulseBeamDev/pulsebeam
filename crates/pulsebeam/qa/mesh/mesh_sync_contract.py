"""Qualify the finite mesh exchange model and its stale-refresh control."""

import argparse
from dataclasses import replace
import os
from pathlib import Path
import re

from admission_model_contract import Check, TRACE_STATE, parse, publish, require, run


def require_trace(run_result, *expected):
    events, _ = parse(run_result[0].log)
    actions = [match[1] for event in events if event.code == TRACE_STATE
               if (match := re.search(r"<([A-Za-z]\w*)\b", event.payload.splitlines()[0]))]
    remaining = iter(actions)
    require(all(action in remaining for action in expected),
            f"expected {expected} in TLC trace, got {actions}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tlc", type=lambda path: Path(path).resolve())
    parser.add_argument("model", type=lambda path: Path(path).resolve())
    args = parser.parse_args()
    output = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    check = Check(
        "mesh-sync", "MeshSync", ("TypeOK", "BilateralEdgeAdmission", "MonotoneEnrollment"),
        property="ConditionalConvergence", specification="FairSpec", check_deadlock=False,
        constants="CONSTANTS\n    AllowStaleRefresh = FALSE",
    )
    result = run(args.tlc, args.model, output, check)
    recovered = "NoRecoveredLaneWitness"
    require_trace(run(args.tlc, args.model, output, replace(
        check, name="recovered-lane-witness", property=None, specification="Spec",
        invariants=(*check.invariants, recovered), violation=recovered,
    )), "Reboot", "OpenLane", "Accept", "RefuseRetired")
    require_trace(run(args.tlc, args.model, output, replace(
        check, name="stale-refresh", property=None, specification="Spec",
        constants=check.constants.replace("FALSE", "TRUE"), violation="MonotoneEnrollment",
    )), "Accept", "Expire", "Accept")
    publish(output, "mesh_sync_model", check, result, assumptions=(
        "two adjacent routers, one reboot, one lane rollover, one queued report per direction",
        "timely final renewal round and weak fairness of each publisher, flusher and active-lane service",
        "protocol abstraction only; no executable Rust refinement",
    ))


if __name__ == "__main__":
    main()
