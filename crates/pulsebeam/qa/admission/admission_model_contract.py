"""Qualify finite TLC results against the exact model and requested checks."""

import argparse
from dataclasses import dataclass, replace
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time

from proof_receipt import proof_identity, write_receipt
from proof_resources import measure


DOMAIN = """\
CONSTANTS
    Peers = {peerA, peerB}
    CutoffParts = {socketPart, endpointPart}
    Candidates = {candidateA, candidateB}
    Incumbent = incumbent
    None = absent
"""
SAFETY = ("TypeOK", "ReservationMatchesSelected", "CommittedWithReservation", "ExclusivePhysicalOwner",
          "ObservedCutoffMatchesAttempt")

TLC_VERSION = "2026.12.16.022133 (rev: 7c00e6c)"
# TLC tool protocol: tlc2.output.EC and MP.
VERSION, BFS, INIT, FINISHED = 2262, 2187, 2189, 2186
INIT_DONE = (2190, 2191)
SUCCESS, STATS = 2193, 2199
TEMPORAL_START, TEMPORAL_END = 2192, 2267
INVARIANT_VIOLATED, TRACE_HEADER = 2110, 2121
TEMPORAL_VIOLATED, COUNTER_EXAMPLE = 2116, 2264
TRACE_STATE, TRACE_STUTTER, TRACE_BACK_EDGE = 2217, 2218, 2122
START = re.compile(r"@!@!@STARTMSG (\d+):(\d+) @!@!@")
END = re.compile(r"@!@!@ENDMSG (\d+) @!@!@")
QUEUE = re.compile(r"([\d,]+) states generated, ([\d,]+) distinct states found, ([\d,]+) states left on queue\.")
COMPLETE_TEMPORAL = re.compile(r"Checking (?:(\d+) branches of )?temporal properties for the complete state space with ([\d,]+) total distinct states at .+")


class Rejected(ValueError):
    """A run that did not establish the requested result."""


def require(condition, reason):
    if not condition:
        raise Rejected(reason)


@dataclass(frozen=True)
class Check:
    name: str
    module: str
    invariants: tuple[str, ...]
    property: str | None = None
    constants: str = ""
    check_deadlock: bool = True
    violation: str | None = None
    specification: str = "Spec"
    temporal_violation: bool = False
    temporal_branches: int = 1

    def config(self):
        lines = [f"SPECIFICATION {self.specification}",
                 "CHECK_DEADLOCK " + ("TRUE" if self.check_deadlock else "FALSE")]
        if self.constants:
            lines.extend(self.constants.splitlines())
        if self.invariants:
            lines.append("INVARIANTS " + " ".join(self.invariants))
        if self.property:
            lines.append(f"PROPERTY {self.property}")
        return "\n".join(lines) + "\n"


@dataclass(frozen=True)
class Run:
    config: str
    source: Path
    model_sha256: str
    exit_code: int | None
    log: str
    dependencies: tuple[tuple[Path, str], ...] = ()


@dataclass(frozen=True)
class Event:
    code: int
    severity: int
    payload: str


def parse(log):
    events, outside = [], []
    header = None
    for line in log.splitlines():
        if start := START.fullmatch(line):
            require(header is None, "nested TLC message")
            header = (int(start[1]), int(start[2]))
            payload = []
        elif end := END.fullmatch(line):
            require(header and header[0] == int(end[1]), "unmatched TLC message terminator")
            events.append(Event(*header, "\n".join(payload)))
            header = None
        elif line.startswith("@!@!@"):
            raise Rejected("malformed TLC message marker")
        elif header:
            payload.append(line)
        else:
            outside.append(line)
    require(header is None, "truncated TLC message")
    return events, outside


def recurring_states(trace):
    states, terminal = trace[:-1], trace[-1:]  # TLC prints the closing step separately.
    require(states and all(event.code == TRACE_STATE and event.payload.startswith(f"{index}: ")
                           for index, event in enumerate(states, 1)),
            "temporal counterexample did not list consecutive states")
    end, = terminal
    closing = end.payload.rstrip("\n")
    if end.code == TRACE_STUTTER:
        require(closing == f"{len(states) + 1}: Stuttering", "malformed TLC stuttering step")
        start = len(states)
    elif end.code == TRACE_BACK_EDGE:
        back_edge = re.fullmatch(r"(\d+): Back to state: <[^\n]+>", closing)
        require(back_edge and 1 <= int(back_edge[1]) <= len(states), "invalid TLC back edge")
        start = int(back_edge[1])
    else:
        raise Rejected("temporal counterexample did not close its cycle")
    return [state.payload for state in states[start - 1:]]


def accept(run, check, model_sha256, dependencies=()):
    require(run.source.name == f"{check.module}.tla" and run.model_sha256 == model_sha256
            and tuple((path.name, digest) for path, digest in run.dependencies) == dependencies,
            "wrong model input")
    require(run.config == check.config(), "configuration does not match the requested specification and checks")
    require(run.exit_code is not None, "TLC timed out")
    events, outside = parse(run.log)
    require(all(outside.count(f"Parsing file {path}") == 1
                for path in (run.source, *(path for path, _ in run.dependencies))),
            "TLC did not parse the staged model and its declared imports")
    require(events and events[0].code == VERSION
            and events[0].payload == f"TLC2 Version {TLC_VERSION}",
            "wrong TLC version")
    codes = [event.code for event in events]
    require(codes.count(BFS) == codes.count(INIT) == codes.count(FINISHED) == 1
            and codes[-1] == FINISHED, "incomplete breadth-first run")
    initial = [i for i, event in enumerate(events) if event.code in INIT_DONE]
    require(len(initial) == 1 and codes.index(BFS) < codes.index(INIT) < initial[0],
            "incomplete initial-state generation")
    errors = [event for event in events if event.severity in (1, 2)]
    if check.violation:
        require(check.violation in check.invariants and not check.property, "invalid invariant control")
        diagnostics = [event for event in errors if event.code != TRACE_HEADER]
        require(run.exit_code == 12 and SUCCESS not in codes and diagnostics == [
            Event(INVARIANT_VIOLATED, 1, f"Invariant {check.violation} is violated.")
        ] and any(event.severity == 4 for event in events[initial[0] + 1:]),
            f"TLC did not reach the named invariant violation {check.violation}")
        return {"violated_invariant": check.violation}

    if check.temporal_violation:
        require(check.property and run.exit_code == 13 and SUCCESS not in codes
                and [(event.code, event.payload.strip()) for event in errors if event.code != COUNTER_EXAMPLE]
                == [(TEMPORAL_VIOLATED, f"Temporal property {check.property} was violated.")],
                "TLC did not refute the configured temporal property")
        trace = [event for event in events if event.severity == 4]
        return {"violated_property": check.property, "recurring_states": recurring_states(trace)}

    require(run.exit_code == 0 and not errors and codes.count(SUCCESS) == codes.count(STATS) == 1
            and initial[0] < codes.index(SUCCESS) < codes.index(STATS), "TLC did not complete successfully")
    counts = QUEUE.fullmatch(events[codes.index(STATS)].payload)
    require(counts is not None, "missing proof of queue exhaustion")
    generated, distinct, queued = (int(count.replace(",", "")) for count in counts.groups())
    require(generated >= distinct > 0 and queued == 0, "TLC did not exhaust a nonempty state queue")
    temporal = [event for event in events if event.code in (TEMPORAL_START, TEMPORAL_END)]
    if check.property:
        require(len(temporal) >= 2 and temporal[-1].code == TEMPORAL_END
                and temporal[-2].code == TEMPORAL_START, "temporal checking did not finish")
        complete = COMPLETE_TEMPORAL.fullmatch(temporal[-2].payload)
        # LiveCheck sums graph sizes over all branches. The supported
        # checks here expect one full reachable graph per branch.
        require(complete and int(complete[1] or 1) == check.temporal_branches
                and int(complete[2].replace(",", "")) == distinct * check.temporal_branches
                and initial[0] < events.index(temporal[-2]) < events.index(temporal[-1]) < codes.index(SUCCESS),
                "temporal check did not cover the complete state space")
    else:
        require(not temporal, "unexpected temporal check in safety-only run")
    return {"generated": generated, "distinct": distinct, "queued": queued, "property": check.property}


def run(tlc, model, output, check, imports=(), *, user_file=None):
    with tempfile.TemporaryDirectory(prefix="pulsebeam-admission-", dir=os.environ["TEST_TMPDIR"]) as temp:
        root = Path(temp).resolve()
        source = root / model.name
        source.write_bytes(model.read_bytes())
        for dependency in imports:
            (root / dependency.name).write_bytes(dependency.read_bytes())
        config = root / "Model.cfg"
        config.write_text(check.config())
        command = [tlc, "-tool", "-workers", "1", "-fp", "0", "-config", config.name]
        if user_file is not None:
            command.extend(["-userFile", str(user_file)])
        command.append(source.stem)
        role = f"tlc-{check.module}-{check.name}".lower().replace("_", "-")
        start = time.monotonic_ns()
        try:
            result = measure(command, role, cwd=root, timeout=45, merge_stderr=True)
            log, exit_code = result.stdout, result.returncode
        except subprocess.TimeoutExpired as error:
            log = (error.stdout or b"").decode(errors="replace")
            exit_code = None
        elapsed_ms = (time.monotonic_ns() - start) // 1_000_000
        observed = Run(config.read_text(), source, hashlib.sha256(source.read_bytes()).hexdigest(), exit_code, log,
                       tuple((root / dep.name, hashlib.sha256((root / dep.name).read_bytes()).hexdigest())
                             for dep in imports))
        (output / f"{check.name}.log").write_text(log)
        (output / f"{check.name}.cfg").write_text(observed.config)
        try:
            evidence = accept(observed, check, hashlib.sha256(model.read_bytes()).hexdigest(),
                              tuple((dep.name, hashlib.sha256(dep.read_bytes()).hexdigest()) for dep in imports))
        except Rejected as error:
            raise Rejected(f"{check.name}: {error} (exit {exit_code})\n{log}") from error
        (output / f"{check.name}.json").write_text(json.dumps({
            "model": check.module, "model_sha256": observed.model_sha256,
            "config_sha256": hashlib.sha256(observed.config.encode()).hexdigest(),
            "invariants": check.invariants, "check_deadlock": check.check_deadlock,
            "exit_code": exit_code, "result": evidence,
        }, indent=2) + "\n")
        print(f"{check.name}: {evidence}")
        return observed, evidence, elapsed_ms


def publish(output, owner, check, result, *, assumptions=()):
    observed, evidence, elapsed_ms = result
    identity = proof_identity(
        owner=f"//crates/pulsebeam:{owner}", engine="tlc",
        sources={observed.source.name: observed.model_sha256,
                 **{path.name: digest for path, digest in observed.dependencies},
                 "Model.cfg": hashlib.sha256(observed.config.encode()).hexdigest()},
        features=("bfs", "workers=1", "fp=0", f"check_deadlock={check.check_deadlock}"),
        tools={"tlc": TLC_VERSION},
        properties=check.invariants + ((check.property,) if check.property else ()),
    )
    write_receipt(output, identity,
                  domain=f"{check.module}: finite reachable state space of the recorded Model.cfg",
                  trust=("TLC fingerprinting", "configured specification and finite constants", *assumptions),
                  cost={"generated": evidence["generated"], "distinct": evidence["distinct"],
                        "elapsed_ms": elapsed_ms})


def reject(description, observed, expected, model_sha256, reason):
    try:
        accept(observed, expected, model_sha256)
    except Rejected as error:
        if str(error) != reason:
            raise
        print(f"{description}: rejected ({error})")
    else:
        raise AssertionError(f"{description}: accepted a result without the requested proof")


def result_contract(tlc, model, output):
    expected = Check("complete", "ResultContract", ("TypeOK",), property="Settled")
    model_sha256 = hashlib.sha256(model.read_bytes()).hexdigest()
    result = run(tlc, model, output, expected)
    complete = result[0]
    reject("wrong TLC build", replace(complete, log=complete.log.replace(TLC_VERSION, "unknown", 1)),
           expected, model_sha256, "wrong TLC version")
    reject("truncated TLC output", replace(complete, log=complete.log.rsplit("\n", 2)[0]), expected,
           model_sha256, "truncated TLC message")
    missing, _, _ = run(tlc, model, output, replace(expected, name="no-invariant", invariants=()))
    reject("missing invariant", missing, expected, model_sha256,
           "configuration does not match the requested specification and checks")
    publish(output, "tlc_result_contract", expected, result)


def admission_check(name, *, attempts=2, revisions=1, generations=2, witness=None,
                    allow_stale=False, allow_early=False):
    constants = DOMAIN + (
        f"    MaxAttempts = {attempts}\n"
        f"    MaxRevision = {revisions}\n"
        f"    MaxGeneration = {generations}\n"
        f"    TrackWitnesses = {str(witness is not None).upper()}\n"
        f"    AllowPriorGeneration = {str(allow_stale).upper()}\n"
        f"    AllowPrematureCommit = {str(allow_early).upper()}\n"
    )
    invariants = (*SAFETY, witness) if witness else SAFETY
    violation = ("ObservedCutoffMatchesAttempt" if allow_stale else
                 "ExclusivePhysicalOwner" if allow_early else witness)
    return Check(name, "AdmissionReplacement", invariants, check_deadlock=False,
                 constants=constants, violation=violation)


def admission_contract(tlc, model, output):
    safe = admission_check("safe")
    result = run(tlc, model, output, safe)
    controls = (
        admission_check("refusal-release-complete", generations=1, witness="FullWitnessNotReached"),
        admission_check("abort-after-final-cutoff", attempts=1, generations=1, revisions=0,
                        witness="AbortAfterRetirementNotReached"),
        admission_check("stale-attempt", revisions=0, allow_stale=True),
        admission_check("early-install", attempts=1, generations=1, revisions=0, allow_early=True),
    )
    for check in controls:
        run(tlc, model, output, check)
    publish(output, "admission_model", safe, result)


def progress_contract(tlc, model, output, imports):
    constants = DOMAIN.replace("{candidateA, candidateB}", "{candidateA}") + """\
    MaxAttempts = 1
    MaxRevision = 1
    MaxGeneration = 2
    TrackWitnesses = FALSE
    AllowPriorGeneration = FALSE
    AllowPrematureCommit = FALSE
    DropCommitFairness = FALSE
"""
    fair = Check("fair", "AdmissionProgress", SAFETY, property="ProgressAndRelease",
                 constants=constants, specification="FairSpec", temporal_branches=2)
    result = run(tlc, model, output, fair, imports)
    for witness in ("NoEligibleCommitWitness", "NoInvalidReservedWitness"):
        run(tlc, model, output, replace(fair, name=witness, property=None,
                                       invariants=(*SAFETY, witness), violation=witness), imports)
    _, control, _ = run(tlc, model, output, replace(
        fair, name="starved-commit", property="EligibleCommits", temporal_violation=True,
        constants=constants.replace("DropCommitFairness = FALSE", "DropCommitFairness = TRUE"),
    ), imports)
    require(all(all(part in state for part in ("attempt = 1", "current = incumbent", "retired |-> TRUE",
                                               "reserved = <<candidateA, 1>>", "authorityCurrent = TRUE"))
                for state in control["recurring_states"]),
            "starvation control did not reach an eligible retired predecessor awaiting commit")
    publish(output, "admission_progress", fair, result, assumptions=(
        "eventual stable matching authority, placement, credit, and responses for a named pending attempt",
        "weak fairness of enabled owner actions and each matching part response",
        "one attempted replacement and two bounded cutoff generations",
    ))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tlc", type=Path)
    parser.add_argument("model", type=Path)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--result-contract", action="store_true")
    mode.add_argument("--progress-import", type=Path)
    args = parser.parse_args()
    output = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    tlc, model = args.tlc.resolve(), args.model.resolve()
    if args.progress_import:
        progress_contract(tlc, model, output, (args.progress_import.resolve(),))
    elif args.result_contract:
        result_contract(tlc, model, output)
    else:
        admission_contract(tlc, model, output)


if __name__ == "__main__":
    main()
